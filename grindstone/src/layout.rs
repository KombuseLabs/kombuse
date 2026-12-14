//! Which files make up one session, decided from their paths alone.
//!
//! [`group`] takes the files below a transcript root, each named by its path
//! relative to that root (`/`-separated), and returns one [`SessionFiles`] per
//! session plus every file that belongs to none, with the [`Reason`]. It
//! never touches a file system: a path only places its file in the layout,
//! and each file comes back as the caller passed it. With
//! [`TranscriptFile`]s (bytes in memory, the path as provenance) a group is
//! ready to derive; a caller can also group paths on disk or locators in a
//! store first and load the bytes of one session at a time.
//!
//! Claude Code, below a Claude projects root (`~/.claude/projects`), as
//! written by CLI 2.1.x (2026-08):
//!
//! - `<project>/<session>.jsonl` is a session's main transcript; `<session>`
//!   is its id.
//! - `<project>/<session>/subagents/**/agent-<id>.jsonl` are its subagent
//!   transcripts (workflow agents in `subagents/workflows/<run>/`), each with
//!   an `agent-<id>.meta.json` beside it if the CLI wrote one.
//! - `<project>/<session>/tool-results/<name>` hold outputs the CLI moved
//!   out of the transcript because they were large; a result names its file
//!   (`toolUseResult.persistedOutputPath`). They belong to the session but
//!   are no transcripts (CLI 2.1.310–2.1.322, 2026-11).
//! - Nothing else belongs to a session: a workflow's `journal.jsonl`,
//!   `<project>/memory/`.
//!
//! Codex, below a Codex home (`~/.codex`), as written by Codex 0.158–0.166
//! (2026-11):
//!
//! - Each `*.jsonl` or `*.jsonl.zst` (compressed once closed) below
//!   `sessions/` or `archived_sessions/` is a rollout, one session. Its id is
//!   read from the content; the file name's last 36 characters (the UUID of
//!   `rollout-<time>-<uuid>.jsonl`) are only a fallback.
//! - Nothing else in a Codex home is a transcript: worktrees, plugins, logs,
//!   `history.jsonl`.
//!
//! Antigravity, below an Antigravity home (`~/.gemini/antigravity`), as
//! written by Antigravity 1.5.x (2026-11):
//!
//! - `brain/<session>/.system_generated/logs/transcript_full.jsonl[.zst]` is
//!   a conversation's full transcript; `<session>` is its id.
//! - `brain/<parent>/.system_generated/subagents/<child>.json` links `<child>`
//!   to `<parent>` (`parent_session_id`) and carries its workspace URIs and
//!   descriptor; it belongs to `<child>`.
//! - `brain/<session>/.system_generated/steps/<step>/output.txt` hold tool
//!   outputs truncated from the transcript; they belong to `<session>`.
//! - Nothing else belongs to a session: compact `transcript.jsonl`, `chunks/`,
//!   `messages/`, `tasks/`, `scratch/`, `conversations/`, `cache/`.

use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::fmt;

use crate::adapters::{
    derive_antigravity_session, derive_codex_session, derive_kai_session, derive_session, Agent,
    AntigravityInput, CodexInput, KaiInput,
};
use crate::session::{SessionInput, SessionOutput, Subagent, TranscriptFile};

/// The files below a root, grouped into sessions.
#[derive(Debug)]
pub struct Grouping<F> {
    /// One entry per session, in the order of their main transcripts' paths.
    pub sessions: Vec<SessionFiles<F>>,
    /// Every file that belongs to no session, in path order.
    pub unassigned: Vec<Unassigned<F>>,
}

/// The files of one session.
#[derive(Clone, Debug)]
pub enum SessionFiles<F> {
    ClaudeCode(ClaudeFiles<F>),
    Codex(CodexFiles<F>),
    Antigravity(AntigravityFiles<F>),
    Kai(KaiFiles<F>),
}

/// A Claude Code session: its main transcript and its subagents.
#[derive(Clone, Debug)]
pub struct ClaudeFiles<F> {
    pub project: String,
    pub session_id: String,
    /// `<project>/<session>.jsonl`
    pub transcript: F,
    /// The subagent transcripts in path order, each with its meta file.
    pub subagents: Vec<Subagent<F>>,
    /// The files below `<project>/<session>/tool-results/`, in path order.
    pub tool_results: Vec<F>,
}

/// A Codex rollout.
#[derive(Clone, Debug)]
pub struct CodexFiles<F> {
    /// The UUID in the file name, for [`CodexInput::session_id_hint`].
    pub session_id_hint: String,
    pub transcript: F,
}

/// An Antigravity conversation: its full transcript, optional parent-written
/// subagent descriptor, and persisted step outputs.
#[derive(Clone, Debug)]
pub struct AntigravityFiles<F> {
    pub session_id: String,
    /// Parent conversation id, known when
    /// `brain/<parent>/.system_generated/subagents/<session_id>.json` exists.
    pub parent_session_id: Option<String>,
    /// `brain/<session_id>/.system_generated/logs/transcript_full.jsonl[.zst]`
    pub transcript: F,
    /// `brain/<parent>/.system_generated/subagents/<session_id>.json`, if present.
    pub subagent_meta: Option<F>,
    /// `brain/<session_id>/.system_generated/steps/<step>/output.txt`, in path order.
    pub step_outputs: Vec<F>,
}

/// A Kai microVM agent session (`events.jsonl[.zst]`) with optional companion
/// metadata (`agent.json`, `result.json`, `burst.json`, `manifest.json`).
#[derive(Clone, Debug)]
pub struct KaiFiles<F> {
    pub session_id_hint: String,
    pub project_hint: String,
    pub run_id_hint: Option<String>,
    pub transcript: F,
    pub agent_meta: Option<F>,
    pub vm_result: Option<F>,
    pub burst_meta: Option<F>,
    pub manifest_meta: Option<F>,
}

/// Path-derived metadata hints for a Kai transcript relative path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KaiPathHints {
    pub session_id_hint: String,
    pub project_hint: String,
    pub run_id_hint: Option<String>,
}

/// Candidate relative companion metadata paths for a Kai transcript.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KaiCompanionPaths {
    pub agent_meta: Vec<String>,
    pub vm_result: Vec<String>,
    pub burst_meta: Vec<String>,
    pub manifest_meta: Vec<String>,
}

/// Derive `session_id_hint`, `project_hint`, and `run_id_hint` from any
/// `/`-separated relative path to a Kai transcript file.
pub fn kai_path_hints(rel_transcript: &str) -> KaiPathHints {
    let parts: Vec<&str> = rel_transcript.split('/').collect();
    match parts.as_slice() {
        // Archived `bang` layout under work root:
        // `<work>/sessions/<session_key>/runs/<run_id>/arms/<arm>/<file>`
        [work, "sessions", skey, "runs", run_id, "arms", arm, _] => KaiPathHints {
            session_id_hint: format!("{skey}-r{run_id}-{arm}"),
            project_hint: (*work).to_string(),
            run_id_hint: Some((*run_id).to_string()),
        },
        // Archived `bang` layout rooted at `<work>/sessions`:
        // `<session_key>/runs/<run_id>/arms/<arm>/<file>`
        [skey, "runs", run_id, "arms", arm, _] => KaiPathHints {
            session_id_hint: format!("{skey}-r{run_id}-{arm}"),
            project_hint: (*skey).to_string(),
            run_id_hint: Some((*run_id).to_string()),
        },
        // Archived `bang` layout rooted at one session dir:
        // `runs/<run_id>/arms/<arm>/<file>`
        ["runs", run_id, "arms", arm, _] => KaiPathHints {
            session_id_hint: format!("r{run_id}-{arm}"),
            project_hint: "kai".to_string(),
            run_id_hint: Some((*run_id).to_string()),
        },
        // Raw `kai burst` storage under bursts root:
        // `<burst_id>/runs/<run_id>/result/<arm>/run/<file>`
        [burst_id, "runs", run_id, "result", arm, "run", _] => KaiPathHints {
            session_id_hint: format!("{burst_id}-r{run_id}-{arm}"),
            project_hint: (*burst_id).to_string(),
            run_id_hint: Some((*run_id).to_string()),
        },
        // Raw `kai burst` storage rooted at one burst dir:
        // `runs/<run_id>/result/<arm>/run/<file>`
        ["runs", run_id, "result", arm, "run", _] => KaiPathHints {
            session_id_hint: format!("r{run_id}-{arm}"),
            project_hint: "kai".to_string(),
            run_id_hint: Some((*run_id).to_string()),
        },
        // Standalone `<run_dir>/<file>`
        [run_dir, _] => KaiPathHints {
            session_id_hint: (*run_dir).to_string(),
            project_hint: (*run_dir).to_string(),
            run_id_hint: None,
        },
        // Arbitrary `--glob` path fallback
        _ => {
            let project_hint = parts
                .first()
                .filter(|_| parts.len() > 1)
                .copied()
                .unwrap_or("kai")
                .to_string();
            let run_id_hint = parts
                .windows(2)
                .find(|w| w[0] == "runs" && !w[1].is_empty())
                .map(|w| w[1].to_string());
            let stem = rel_transcript
                .strip_suffix(".jsonl.zst")
                .or_else(|| rel_transcript.strip_suffix(".jsonl"))
                .unwrap_or(rel_transcript);
            let session_id_hint = stem.replace('/', "-");
            KaiPathHints {
                session_id_hint,
                project_hint,
                run_id_hint,
            }
        }
    }
}

/// Relative candidate paths for companion Kai metadata files (`agent.json`,
/// `result.json`, `burst.json`, `manifest.json`), strictly bounded within the
/// scan root (no `..` traversal).
pub fn kai_companion_paths(rel_transcript: &str) -> KaiCompanionPaths {
    let dir = rel_transcript
        .rsplit_once('/')
        .map_or("", |(parent, _)| parent);
    let join_rel = |base: &str, name: &str| {
        if base.is_empty() {
            name.to_string()
        } else {
            format!("{base}/{name}")
        }
    };
    let agent_meta = vec![join_rel(dir, "agent.json"), join_rel(dir, "agent.json.zst")];
    let vm_result = vec![
        join_rel(dir, "result.json"),
        join_rel(dir, "result.json.zst"),
    ];
    let mut burst_meta = Vec::new();
    let mut manifest_meta = Vec::new();
    let mut cur = dir;
    for _ in 0..=6 {
        burst_meta.push(join_rel(cur, "burst.json"));
        burst_meta.push(join_rel(cur, "burst.json.zst"));
        manifest_meta.push(join_rel(cur, "manifest.json"));
        manifest_meta.push(join_rel(cur, "manifest.json.zst"));
        if cur.is_empty() {
            break;
        }
        cur = cur.rsplit_once('/').map_or("", |(parent, _)| parent);
    }
    KaiCompanionPaths {
        agent_meta,
        vm_result,
        burst_meta,
        manifest_meta,
    }
}

/// A file that belongs to no session.
#[derive(Clone, Debug)]
pub struct Unassigned<F> {
    pub file: F,
    pub reason: Reason,
}

/// Why a file belongs to no session.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Reason {
    /// Not a session's file, or not where the agent keeps them: a workflow's
    /// `journal.jsonl`, `memory/`, anything in a Codex home outside
    /// `sessions/` and `archived_sessions/`.
    NotATranscript,
    /// A subagent transcript below `<project>/<session>/subagents/`, the
    /// meta file of one, or a file below `<project>/<session>/tool-results/`,
    /// while `<project>/<session>.jsonl` is missing.
    NoMainTranscript,
    /// An `agent-<id>.meta.json` without `agent-<id>.jsonl` beside it.
    NoSubagentTranscript,
    /// The path was given before; only the first file under it is grouped.
    DuplicatePath,
}

impl Reason {
    pub fn as_str(self) -> &'static str {
        match self {
            Reason::NotATranscript => "not_a_transcript",
            Reason::NoMainTranscript => "no_main_transcript",
            Reason::NoSubagentTranscript => "no_subagent_transcript",
            Reason::DuplicatePath => "duplicate_path",
        }
    }
}

impl fmt::Display for Reason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Group the files below an `agent`'s transcript root into sessions.
/// `path` names each file relative to that root, `/`-separated. The order of
/// `files` only decides which of two files under one path is grouped.
///
/// ```
/// use grindstone::layout::{group, Reason};
/// use grindstone::{Agent, TranscriptFile};
///
/// let files = [
///     TranscriptFile { path: "-home-dev-app/3f1c.jsonl", bytes: b"" },
///     TranscriptFile { path: "-home-dev-app/3f1c/subagents/agent-a1.jsonl", bytes: b"" },
///     TranscriptFile { path: "-home-dev-app/3f1c/subagents/agent-a1.meta.json", bytes: b"{}" },
///     TranscriptFile { path: "-home-dev-app/memory/MEMORY.md", bytes: b"" },
/// ];
/// let grouping = group(Agent::ClaudeCode, files, |f| f.path);
/// assert_eq!(grouping.sessions.len(), 1);
/// assert_eq!(grouping.unassigned[0].reason, Reason::NotATranscript);
/// for session in &grouping.sessions {
///     let out = session.derive(false);
/// }
/// ```
pub fn group<F>(
    agent: Agent,
    files: impl IntoIterator<Item = F>,
    path: impl Fn(&F) -> &str,
) -> Grouping<F> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut unassigned: Vec<(String, Unassigned<F>)> = Vec::new();
    let mut placed: Vec<(String, Place, F)> = Vec::new();
    for file in files {
        let p = path(&file).to_string();
        let reason = if seen.contains(&p) {
            Reason::DuplicatePath
        } else {
            seen.insert(p.clone());
            match place(agent, &p) {
                Some(place) => {
                    placed.push((p, place, file));
                    continue;
                }
                None => Reason::NotATranscript,
            }
        };
        unassigned.push((p, Unassigned { file, reason }));
    }
    placed.sort_by(|a, b| a.0.cmp(&b.0));

    let mut sessions: Vec<(String, SessionFiles<F>)> = Vec::new();
    // (project, session id) -> index into `sessions`
    let mut mains: HashMap<(String, String), usize> = HashMap::new();
    let mut subagents: Vec<(String, (String, String), F)> = Vec::new();
    let mut tool_results: Vec<(String, (String, String), F)> = Vec::new();
    // the subagent transcript's path -> (meta path, session, meta)
    let mut metas: HashMap<String, (String, (String, String), F)> = HashMap::new();
    // Antigravity: session_id -> index into `sessions`
    let mut ag_mains: HashMap<String, usize> = HashMap::new();
    let mut ag_metas: Vec<(String, String, String, F)> = Vec::new(); // (path, parent_id, child_id, file)
    let mut ag_step_outputs: Vec<(String, String, F)> = Vec::new(); // (path, session_id, file)
                                                                    // Kai: dir -> index into `sessions`
    let mut kai_mains: HashMap<String, usize> = HashMap::new();
    let mut kai_agents: Vec<(String, String, F)> = Vec::new(); // (path, dir, file)
    let mut kai_vm_results: Vec<(String, String, F)> = Vec::new(); // (path, dir, file)
    for (p, place, file) in placed {
        match place {
            Place::Main {
                project,
                session_id,
            } => {
                mains.insert((project.clone(), session_id.clone()), sessions.len());
                let files = ClaudeFiles {
                    project,
                    session_id,
                    transcript: file,
                    subagents: Vec::new(),
                    tool_results: Vec::new(),
                };
                sessions.push((p, SessionFiles::ClaudeCode(files)));
            }
            Place::Subagent { session } => subagents.push((p, session, file)),
            Place::ToolResult { session } => tool_results.push((p, session, file)),
            Place::Meta {
                session,
                transcript,
            } => {
                metas.insert(transcript, (p, session, file));
            }
            Place::Rollout { session_id_hint } => {
                let files = CodexFiles {
                    session_id_hint,
                    transcript: file,
                };
                sessions.push((p, SessionFiles::Codex(files)));
            }
            Place::AntigravityTranscript { session_id } => {
                if ag_mains.contains_key(&session_id) {
                    unassigned.push((
                        p,
                        Unassigned {
                            file,
                            reason: Reason::DuplicatePath,
                        },
                    ));
                } else {
                    ag_mains.insert(session_id.clone(), sessions.len());
                    let files = AntigravityFiles {
                        session_id,
                        parent_session_id: None,
                        transcript: file,
                        subagent_meta: None,
                        step_outputs: Vec::new(),
                    };
                    sessions.push((p, SessionFiles::Antigravity(files)));
                }
            }
            Place::AntigravitySubagentMeta {
                parent_id,
                child_id,
            } => {
                ag_metas.push((p, parent_id, child_id, file));
            }
            Place::AntigravityStepOutput { session_id } => {
                ag_step_outputs.push((p, session_id, file));
            }
            Place::KaiTranscript {
                dir,
                session_id_hint,
                project_hint,
                run_id_hint,
            } => {
                if let std::collections::hash_map::Entry::Vacant(entry) = kai_mains.entry(dir) {
                    entry.insert(sessions.len());
                    let files = KaiFiles {
                        session_id_hint,
                        project_hint,
                        run_id_hint,
                        transcript: file,
                        agent_meta: None,
                        vm_result: None,
                        burst_meta: None,
                        manifest_meta: None,
                    };
                    sessions.push((p, SessionFiles::Kai(files)));
                } else {
                    unassigned.push((
                        p,
                        Unassigned {
                            file,
                            reason: Reason::DuplicatePath,
                        },
                    ));
                }
            }
            Place::KaiAgentMeta { dir } => kai_agents.push((p, dir, file)),
            Place::KaiVmResult { dir } => kai_vm_results.push((p, dir, file)),
        }
    }
    // subagents in path order, so each session lists them in path order
    for (p, session, file) in subagents {
        let meta = metas.remove(&p);
        match mains.get(&session).map(|&i| &mut sessions[i].1) {
            Some(SessionFiles::ClaudeCode(main)) => main.subagents.push(Subagent {
                transcript: file,
                meta: meta.map(|(_, _, m)| m),
            }),
            _ => {
                let reason = Reason::NoMainTranscript;
                unassigned.push((p, Unassigned { file, reason }));
                if let Some((mp, _, m)) = meta {
                    unassigned.push((mp, Unassigned { file: m, reason }));
                }
            }
        }
    }
    // tool results in path order, as `placed` is sorted
    for (p, session, file) in tool_results {
        match mains.get(&session).map(|&i| &mut sessions[i].1) {
            Some(SessionFiles::ClaudeCode(main)) => main.tool_results.push(file),
            _ => {
                let reason = Reason::NoMainTranscript;
                unassigned.push((p, Unassigned { file, reason }));
            }
        }
    }
    for (_, (p, _, file)) in metas {
        let reason = Reason::NoSubagentTranscript;
        unassigned.push((p, Unassigned { file, reason }));
    }
    // Antigravity subagent descriptors attach to their child session
    for (p, parent_id, child_id, file) in ag_metas {
        match ag_mains.get(&child_id).map(|&i| &mut sessions[i].1) {
            Some(SessionFiles::Antigravity(child)) if child.subagent_meta.is_none() => {
                child.parent_session_id = Some(parent_id);
                child.subagent_meta = Some(file);
            }
            Some(SessionFiles::Antigravity(_)) => {
                unassigned.push((
                    p,
                    Unassigned {
                        file,
                        reason: Reason::DuplicatePath,
                    },
                ));
            }
            _ => {
                unassigned.push((
                    p,
                    Unassigned {
                        file,
                        reason: Reason::NoMainTranscript,
                    },
                ));
            }
        }
    }
    // Antigravity persisted step outputs in path order
    for (p, session_id, file) in ag_step_outputs {
        match ag_mains.get(&session_id).map(|&i| &mut sessions[i].1) {
            Some(SessionFiles::Antigravity(sess)) => sess.step_outputs.push(file),
            _ => {
                unassigned.push((
                    p,
                    Unassigned {
                        file,
                        reason: Reason::NoMainTranscript,
                    },
                ));
            }
        }
    }
    // Kai per-arm companion metadata (`agent.json`, `result.json`)
    for (p, dir, file) in kai_agents {
        match kai_mains.get(&dir).map(|&i| &mut sessions[i].1) {
            Some(SessionFiles::Kai(sess)) if sess.agent_meta.is_none() => {
                sess.agent_meta = Some(file);
            }
            Some(SessionFiles::Kai(_)) => {
                unassigned.push((
                    p,
                    Unassigned {
                        file,
                        reason: Reason::DuplicatePath,
                    },
                ));
            }
            _ => {
                unassigned.push((
                    p,
                    Unassigned {
                        file,
                        reason: Reason::NoMainTranscript,
                    },
                ));
            }
        }
    }
    for (p, dir, file) in kai_vm_results {
        match kai_mains.get(&dir).map(|&i| &mut sessions[i].1) {
            Some(SessionFiles::Kai(sess)) if sess.vm_result.is_none() => {
                sess.vm_result = Some(file);
            }
            Some(SessionFiles::Kai(_)) => {
                unassigned.push((
                    p,
                    Unassigned {
                        file,
                        reason: Reason::DuplicatePath,
                    },
                ));
            }
            _ => {
                unassigned.push((
                    p,
                    Unassigned {
                        file,
                        reason: Reason::NoMainTranscript,
                    },
                ));
            }
        }
    }

    // stable: duplicates keep the order they were given in
    unassigned.sort_by(|a, b| a.0.cmp(&b.0));
    Grouping {
        sessions: sessions.into_iter().map(|(_, s)| s).collect(),
        unassigned: unassigned.into_iter().map(|(_, u)| u).collect(),
    }
}

/// Whether files below the directory `dir` (relative to the root,
/// `/`-separated, `""` for the root itself) can belong to a session. A caller
/// listing a root on disk need not look into a directory where this is false;
/// a Codex home also holds git worktrees and plugins.
pub fn may_hold_sessions(agent: Agent, dir: &str) -> bool {
    if dir.is_empty() {
        return true;
    }
    let parts: Vec<&str> = dir.split('/').collect();
    match agent {
        Agent::ClaudeCode => matches!(
            parts.as_slice(),
            [_] | [_, _] | [_, _, "subagents", ..] | [_, _, "tool-results"]
        ),
        Agent::Codex => matches!(parts.as_slice(), ["sessions" | "archived_sessions", ..]),
        Agent::Antigravity => match parts.as_slice() {
            ["brain"]
            | ["brain", _]
            | ["brain", _, ".system_generated"]
            | ["brain", _, ".system_generated", "logs" | "subagents" | "steps"] => true,
            ["brain", _, ".system_generated", "steps", step] => {
                !step.is_empty() && step.bytes().all(|b| b.is_ascii_digit())
            }
            _ => false,
        },
        Agent::Kai => match parts.as_slice() {
            // Skip known heavy non-session directories at top level.
            [top] => !matches!(
                *top,
                ".git" | "node_modules" | "target" | "git-mirrors" | ".deepseek-jobs"
            ),
            // Archived `bang` layout under work root:
            // `<work>/sessions/<session_key>/runs/<run_id>/arms/<arm>`
            [_, "sessions"]
            | [_, "sessions", _]
            | [_, "sessions", _, "runs"]
            | [_, "sessions", _, "runs", _]
            | [_, "sessions", _, "runs", _, "arms"]
            | [_, "sessions", _, "runs", _, "arms", _] => true,
            // Archived `bang` layout rooted at `<work>/sessions` OR raw `kai burst` under bursts root:
            // `<session_key>/runs/<run_id>/arms/<arm>`
            // `<burst_id>/runs/<run_id>/result/<arm>/run`
            [_, "runs"]
            | [_, "runs", _]
            | [_, "runs", _, "arms"]
            | [_, "runs", _, "arms", _]
            | [_, "runs", _, "result"]
            | [_, "runs", _, "result", _]
            | [_, "runs", _, "result", _, "run"] => true,
            // Rooted directly at a single burst / session dir (`["runs"]` is already admitted by `[top]`):
            ["runs", _]
            | ["runs", _, "arms"]
            | ["runs", _, "arms", _]
            | ["runs", _, "result"]
            | ["runs", _, "result", _]
            | ["runs", _, "result", _, "run"] => true,
            _ => false,
        },
    }
}

/// Where a path lies in a layout.
enum Place {
    /// `<project>/<session>.jsonl`
    Main { project: String, session_id: String },
    /// `<project>/<session>/subagents/**/agent-<id>.jsonl`
    Subagent { session: (String, String) },
    /// `<project>/<session>/tool-results/<name>`
    ToolResult { session: (String, String) },
    /// `agent-<id>.meta.json` beside `transcript`, `agent-<id>.jsonl`
    Meta {
        session: (String, String),
        transcript: String,
    },
    /// `{sessions,archived_sessions}/**/*.jsonl[.zst]`
    Rollout { session_id_hint: String },
    /// `brain/<session>/.system_generated/logs/transcript_full.jsonl[.zst]`
    AntigravityTranscript { session_id: String },
    /// `brain/<parent>/.system_generated/subagents/<child>.json`
    AntigravitySubagentMeta { parent_id: String, child_id: String },
    /// `brain/<session>/.system_generated/steps/<step>/output.txt`
    AntigravityStepOutput { session_id: String },
    /// Kai `events.jsonl[.zst]` in a recognized run/arm directory
    KaiTranscript {
        dir: String,
        session_id_hint: String,
        project_hint: String,
        run_id_hint: Option<String>,
    },
    /// Kai sibling `agent.json[.zst]`
    KaiAgentMeta { dir: String },
    /// Kai sibling `result.json[.zst]`
    KaiVmResult { dir: String },
}

/// The place of the file at `path`, `None` if it is not a transcript.
fn place(agent: Agent, path: &str) -> Option<Place> {
    let parts: Vec<&str> = path.split('/').collect();
    match (agent, parts.as_slice()) {
        (Agent::ClaudeCode, [project, name]) => {
            let session_id = name.strip_suffix(".jsonl")?;
            Some(Place::Main {
                project: project.to_string(),
                session_id: session_id.to_string(),
            })
        }
        (Agent::ClaudeCode, [project, session_id, "tool-results", name]) if !name.is_empty() => {
            Some(Place::ToolResult {
                session: (project.to_string(), session_id.to_string()),
            })
        }
        (Agent::ClaudeCode, [project, session_id, "subagents", .., name]) => {
            if !name.starts_with("agent-") {
                return None;
            }
            let session = (project.to_string(), session_id.to_string());
            if name.ends_with(".jsonl") {
                return Some(Place::Subagent { session });
            }
            let stem = name.strip_suffix(".meta.json")?;
            let dir = &path[..path.len() - name.len()];
            Some(Place::Meta {
                session,
                transcript: format!("{dir}{stem}.jsonl"),
            })
        }
        (Agent::Codex, ["sessions" | "archived_sessions", .., name]) => {
            let stem = name
                .strip_suffix(".jsonl.zst")
                .or_else(|| name.strip_suffix(".jsonl"))?;
            let hint = stem.get(stem.len().saturating_sub(36)..).unwrap_or(stem);
            Some(Place::Rollout {
                session_id_hint: hint.to_string(),
            })
        }
        (
            Agent::Antigravity,
            ["brain", session_id, ".system_generated", "logs", "transcript_full.jsonl" | "transcript_full.jsonl.zst"],
        ) if !session_id.is_empty() => Some(Place::AntigravityTranscript {
            session_id: (*session_id).to_string(),
        }),
        (Agent::Antigravity, ["brain", parent_id, ".system_generated", "subagents", name])
            if !parent_id.is_empty() =>
        {
            let child_id = name.strip_suffix(".json")?;
            if child_id.is_empty() {
                return None;
            }
            Some(Place::AntigravitySubagentMeta {
                parent_id: (*parent_id).to_string(),
                child_id: child_id.to_string(),
            })
        }
        (
            Agent::Antigravity,
            ["brain", session_id, ".system_generated", "steps", step, "output.txt"],
        ) if !session_id.is_empty()
            && !step.is_empty()
            && step.bytes().all(|b| b.is_ascii_digit()) =>
        {
            Some(Place::AntigravityStepOutput {
                session_id: (*session_id).to_string(),
            })
        }
        (Agent::Kai, _) => place_kai(path, &parts),
        _ => None,
    }
}

fn is_kai_arm_dir(dir_parts: &[&str]) -> bool {
    matches!(
        dir_parts,
        [] | [_]
            | [_, "sessions", _, "runs", _, "arms", _]
            | [_, "runs", _, "arms", _]
            | ["runs", _, "arms", _]
            | [_, "runs", _, "result", _, "run"]
            | ["runs", _, "result", _, "run"]
    )
}

fn place_kai(path: &str, parts: &[&str]) -> Option<Place> {
    let (&name, dir_parts) = parts.split_last()?;
    if !is_kai_arm_dir(dir_parts) {
        return None;
    }
    let dir = dir_parts.join("/");
    match name {
        "events.jsonl" | "events.jsonl.zst" => {
            let hints = kai_path_hints(path);
            Some(Place::KaiTranscript {
                dir,
                session_id_hint: hints.session_id_hint,
                project_hint: hints.project_hint,
                run_id_hint: hints.run_id_hint,
            })
        }
        "agent.json" | "agent.json.zst" => Some(Place::KaiAgentMeta { dir }),
        "result.json" | "result.json.zst" => Some(Place::KaiVmResult { dir }),
        _ => None,
    }
}

impl<F> SessionFiles<F> {
    /// The main transcript (Claude Code / Antigravity / Kai) or the rollout (Codex).
    pub fn transcript(&self) -> &F {
        match self {
            SessionFiles::ClaudeCode(c) => &c.transcript,
            SessionFiles::Codex(c) => &c.transcript,
            SessionFiles::Antigravity(a) => &a.transcript,
            SessionFiles::Kai(k) => &k.transcript,
        }
    }

    /// Every file of the session: the main transcript, then any subagent
    /// transcripts/meta files, then companion metadata and persisted tool/step outputs.
    pub fn files(&self) -> impl Iterator<Item = &F> {
        let (subagents, extra_metas, tool_results): (&[Subagent<F>], [Option<&F>; 4], &[F]) =
            match self {
                SessionFiles::ClaudeCode(c) => {
                    (&c.subagents, [None, None, None, None], &c.tool_results)
                }
                SessionFiles::Codex(_) => (&[], [None, None, None, None], &[]),
                SessionFiles::Antigravity(a) => (
                    &[],
                    [a.subagent_meta.as_ref(), None, None, None],
                    &a.step_outputs,
                ),
                SessionFiles::Kai(k) => (
                    &[],
                    [
                        k.agent_meta.as_ref(),
                        k.vm_result.as_ref(),
                        k.burst_meta.as_ref(),
                        k.manifest_meta.as_ref(),
                    ],
                    &[],
                ),
            };
        let subagent_files = subagents
            .iter()
            .flat_map(|s| std::iter::once(&s.transcript).chain(&s.meta));
        std::iter::once(self.transcript())
            .chain(subagent_files)
            .chain(extra_metas.into_iter().flatten())
            .chain(tool_results)
    }

    pub fn as_ref(&self) -> SessionFiles<&F> {
        match self {
            SessionFiles::ClaudeCode(c) => SessionFiles::ClaudeCode(ClaudeFiles {
                project: c.project.clone(),
                session_id: c.session_id.clone(),
                transcript: &c.transcript,
                subagents: c
                    .subagents
                    .iter()
                    .map(|s| Subagent {
                        transcript: &s.transcript,
                        meta: s.meta.as_ref(),
                    })
                    .collect(),
                tool_results: c.tool_results.iter().collect(),
            }),
            SessionFiles::Codex(c) => SessionFiles::Codex(CodexFiles {
                session_id_hint: c.session_id_hint.clone(),
                transcript: &c.transcript,
            }),
            SessionFiles::Antigravity(a) => SessionFiles::Antigravity(AntigravityFiles {
                session_id: a.session_id.clone(),
                parent_session_id: a.parent_session_id.clone(),
                transcript: &a.transcript,
                subagent_meta: a.subagent_meta.as_ref(),
                step_outputs: a.step_outputs.iter().collect(),
            }),
            SessionFiles::Kai(k) => SessionFiles::Kai(KaiFiles {
                session_id_hint: k.session_id_hint.clone(),
                project_hint: k.project_hint.clone(),
                run_id_hint: k.run_id_hint.clone(),
                transcript: &k.transcript,
                agent_meta: k.agent_meta.as_ref(),
                vm_result: k.vm_result.as_ref(),
                burst_meta: k.burst_meta.as_ref(),
                manifest_meta: k.manifest_meta.as_ref(),
            }),
        }
    }

    /// The same session with each file replaced by `f(file)`, called in the
    /// order of [`SessionFiles::files`].
    pub fn map<G>(self, mut f: impl FnMut(F) -> G) -> SessionFiles<G> {
        match self.try_map(|file| Ok::<G, Infallible>(f(file))) {
            Ok(session) => session,
            Err(never) => match never {},
        }
    }

    /// [`SessionFiles::map`] with a fallible `f`; stops at its first error.
    pub fn try_map<G, E>(self, mut f: impl FnMut(F) -> Result<G, E>) -> Result<SessionFiles<G>, E> {
        Ok(match self {
            SessionFiles::ClaudeCode(c) => {
                let transcript = f(c.transcript)?;
                let mut subagents = Vec::with_capacity(c.subagents.len());
                for s in c.subagents {
                    let transcript = f(s.transcript)?;
                    let meta = s.meta.map(&mut f).transpose()?;
                    subagents.push(Subagent { transcript, meta });
                }
                let mut tool_results = Vec::with_capacity(c.tool_results.len());
                for t in c.tool_results {
                    tool_results.push(f(t)?);
                }
                SessionFiles::ClaudeCode(ClaudeFiles {
                    project: c.project,
                    session_id: c.session_id,
                    transcript,
                    subagents,
                    tool_results,
                })
            }
            SessionFiles::Codex(c) => SessionFiles::Codex(CodexFiles {
                session_id_hint: c.session_id_hint,
                transcript: f(c.transcript)?,
            }),
            SessionFiles::Antigravity(a) => {
                let transcript = f(a.transcript)?;
                let subagent_meta = a.subagent_meta.map(&mut f).transpose()?;
                let mut step_outputs = Vec::with_capacity(a.step_outputs.len());
                for s in a.step_outputs {
                    step_outputs.push(f(s)?);
                }
                SessionFiles::Antigravity(AntigravityFiles {
                    session_id: a.session_id,
                    parent_session_id: a.parent_session_id,
                    transcript,
                    subagent_meta,
                    step_outputs,
                })
            }
            SessionFiles::Kai(k) => {
                let transcript = f(k.transcript)?;
                let agent_meta = k.agent_meta.map(&mut f).transpose()?;
                let vm_result = k.vm_result.map(&mut f).transpose()?;
                let burst_meta = k.burst_meta.map(&mut f).transpose()?;
                let manifest_meta = k.manifest_meta.map(&mut f).transpose()?;
                SessionFiles::Kai(KaiFiles {
                    session_id_hint: k.session_id_hint,
                    project_hint: k.project_hint,
                    run_id_hint: k.run_id_hint,
                    transcript,
                    agent_meta,
                    vm_result,
                    burst_meta,
                    manifest_meta,
                })
            }
        })
    }
}

impl SessionFiles<TranscriptFile<'_>> {
    /// Derive the session with the adapter for its CLI version
    /// ([`derive_session`], [`derive_codex_session`], [`derive_antigravity_session`],
    /// [`derive_kai_session`]).
    pub fn derive(&self, include_text: bool) -> SessionOutput {
        self.derive_with_cwd(None, include_text)
    }

    /// Like [`SessionFiles::derive`], supplying an optional working directory
    /// hint for agents whose transcript JSONL does not record one (Antigravity).
    pub fn derive_with_cwd(&self, cwd: Option<&str>, include_text: bool) -> SessionOutput {
        match self {
            SessionFiles::ClaudeCode(c) => derive_session(&c.input(include_text)),
            SessionFiles::Codex(c) => derive_codex_session(&c.input(include_text)),
            SessionFiles::Antigravity(a) => derive_antigravity_session(&a.input(cwd, include_text)),
            SessionFiles::Kai(k) => derive_kai_session(&k.input(include_text)),
        }
    }
}

impl ClaudeFiles<TranscriptFile<'_>> {
    pub fn input(&self, include_text: bool) -> SessionInput<'_> {
        SessionInput {
            session_id: &self.session_id,
            project: &self.project,
            transcript: self.transcript,
            subagents: &self.subagents,
            tool_results: &self.tool_results,
            include_text,
        }
    }
}

impl CodexFiles<TranscriptFile<'_>> {
    pub fn input(&self, include_text: bool) -> CodexInput<'_> {
        CodexInput {
            transcript: self.transcript,
            session_id_hint: &self.session_id_hint,
            include_text,
        }
    }
}

impl AntigravityFiles<TranscriptFile<'_>> {
    pub fn input<'a>(&'a self, cwd: Option<&'a str>, include_text: bool) -> AntigravityInput<'a> {
        AntigravityInput {
            session_id: &self.session_id,
            parent_session_id: self.parent_session_id.as_deref(),
            cwd,
            transcript: self.transcript,
            subagent_meta: self.subagent_meta,
            step_outputs: &self.step_outputs,
            include_text,
        }
    }
}

impl KaiFiles<TranscriptFile<'_>> {
    pub fn input(&self, include_text: bool) -> KaiInput<'_> {
        KaiInput {
            session_id_hint: &self.session_id_hint,
            project_hint: &self.project_hint,
            run_id_hint: self.run_id_hint.as_deref(),
            transcript: self.transcript,
            agent_meta: self.agent_meta,
            vm_result: self.vm_result,
            burst_meta: self.burst_meta,
            manifest_meta: self.manifest_meta,
            include_text,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reasons(g: &Grouping<&'static str>) -> Vec<(&'static str, Reason)> {
        g.unassigned.iter().map(|u| (u.file, u.reason)).collect()
    }

    fn claude(files: &[&'static str]) -> Grouping<&'static str> {
        group(Agent::ClaudeCode, files.iter().copied(), |f| *f)
    }

    fn codex(files: &[&'static str]) -> Grouping<&'static str> {
        group(Agent::Codex, files.iter().copied(), |f| *f)
    }

    const CLAUDE: &[&str] = &[
        "proj/s1/subagents/workflows/wf-1/agent-w.meta.json",
        "proj/s1/subagents/agent-b.meta.json",
        "proj/s1/subagents/agent-b.jsonl",
        "proj/s1.jsonl",
        "proj/s1/subagents/agent-a.jsonl",
        "proj/s1/subagents/workflows/wf-1/agent-w.jsonl",
        "proj/s1/subagents/workflows/wf-1/journal.jsonl",
        "proj/s1/subagents/agent-gone.meta.json",
        "proj/s1/tool-results/toolu_1.txt",
        "proj/s1/agent-x.jsonl",
        "proj/s2.jsonl",
        "proj/s3/subagents/agent-o.jsonl",
        "proj/s3/subagents/agent-o.meta.json",
        "proj/s3/tool-results/b2.txt",
        "proj/s1/tool-results/deeper/b3.txt",
        "proj/s1/tool-results/a0.txt",
        "proj/memory/MEMORY.md",
        "proj/notes.txt",
        "stray.jsonl",
        "other/s1.jsonl",
        "proj/s1.jsonl",
    ];

    #[test]
    fn claude_sessions_hold_their_subagents_and_meta_files() {
        let g = claude(CLAUDE);
        let mains: Vec<_> = g.sessions.iter().map(|s| *s.transcript()).collect();
        assert_eq!(mains, ["other/s1.jsonl", "proj/s1.jsonl", "proj/s2.jsonl"]);

        let SessionFiles::ClaudeCode(s1) = &g.sessions[1] else {
            panic!("a Claude Code session")
        };
        assert_eq!(
            (s1.project.as_str(), s1.session_id.as_str()),
            ("proj", "s1")
        );
        let subagents: Vec<_> = s1
            .subagents
            .iter()
            .map(|s| (s.transcript, s.meta))
            .collect();
        assert_eq!(
            subagents,
            [
                ("proj/s1/subagents/agent-a.jsonl", None),
                (
                    "proj/s1/subagents/agent-b.jsonl",
                    Some("proj/s1/subagents/agent-b.meta.json")
                ),
                (
                    "proj/s1/subagents/workflows/wf-1/agent-w.jsonl",
                    Some("proj/s1/subagents/workflows/wf-1/agent-w.meta.json")
                ),
            ]
        );
        assert_eq!(
            s1.tool_results,
            [
                "proj/s1/tool-results/a0.txt",
                "proj/s1/tool-results/toolu_1.txt"
            ]
        );
        // a session id may repeat across projects; each is its own session
        let SessionFiles::ClaudeCode(other) = &g.sessions[0] else {
            panic!("a Claude Code session")
        };
        assert_eq!(
            (other.project.as_str(), other.session_id.as_str()),
            ("other", "s1")
        );
        assert!(other.subagents.is_empty());
    }

    #[test]
    fn claude_files_outside_a_session_say_why() {
        use Reason::*;
        assert_eq!(
            reasons(&claude(CLAUDE)),
            [
                ("proj/memory/MEMORY.md", NotATranscript),
                ("proj/notes.txt", NotATranscript),
                ("proj/s1.jsonl", DuplicatePath),
                ("proj/s1/agent-x.jsonl", NotATranscript),
                (
                    "proj/s1/subagents/agent-gone.meta.json",
                    NoSubagentTranscript
                ),
                (
                    "proj/s1/subagents/workflows/wf-1/journal.jsonl",
                    NotATranscript
                ),
                ("proj/s1/tool-results/deeper/b3.txt", NotATranscript),
                ("proj/s3/subagents/agent-o.jsonl", NoMainTranscript),
                ("proj/s3/subagents/agent-o.meta.json", NoMainTranscript),
                ("proj/s3/tool-results/b2.txt", NoMainTranscript),
                ("stray.jsonl", NotATranscript),
            ]
        );
    }

    #[test]
    fn codex_rollouts_are_sessions_of_their_own() {
        let files = &[
            "sessions/2026/08/10/rollout-2026-08-10T11-00-00-0199a6f0-0000-7000-8000-0000000000a1.jsonl",
            "archived_sessions/rollout-2026-08-09T09-00-00-0199a6f0-0000-7000-8000-0000000000e1.jsonl.zst",
            "sessions/short.jsonl",
            "sessions/2026/08/10/notes.txt",
            "history.jsonl",
            "worktrees/x/sessions/a.jsonl",
            "sessions",
        ];
        let g = codex(files);
        let hints: Vec<_> = g
            .sessions
            .iter()
            .map(|s| match s {
                SessionFiles::Codex(c) => (c.transcript, c.session_id_hint.as_str()),
                _ => panic!("a Codex session"),
            })
            .collect();
        assert_eq!(
            hints,
            [
                (files[1], "0199a6f0-0000-7000-8000-0000000000e1"),
                (files[0], "0199a6f0-0000-7000-8000-0000000000a1"),
                (files[2], "short"),
            ]
        );
        let reason = Reason::NotATranscript;
        assert_eq!(
            reasons(&g),
            [
                ("history.jsonl", reason),
                ("sessions", reason),
                ("sessions/2026/08/10/notes.txt", reason),
                ("worktrees/x/sessions/a.jsonl", reason),
            ]
        );
    }

    #[test]
    fn grouping_ignores_input_order() {
        let shape = |g: Grouping<&'static str>| {
            let sessions: Vec<Vec<&str>> = g
                .sessions
                .iter()
                .map(|s| s.files().copied().collect())
                .collect();
            (sessions, reasons(&g))
        };
        let reversed: Vec<_> = CLAUDE.iter().rev().copied().collect();
        assert_eq!(shape(claude(CLAUDE)), shape(claude(&reversed)));
    }

    /// A walker that skips directories `may_hold_sessions` rejects misses no
    /// session file, and skips the places that hold none.
    #[test]
    fn may_hold_sessions_admits_every_session_file() {
        for (agent, g) in [
            (Agent::ClaudeCode, claude(CLAUDE)),
            (
                Agent::Codex,
                codex(&[
                    "sessions/2026/08/10/r.jsonl",
                    "archived_sessions/r.jsonl.zst",
                ]),
            ),
        ] {
            for file in g
                .sessions
                .iter()
                .flat_map(|s| s.files().copied().collect::<Vec<_>>())
            {
                let mut dir = file;
                while let Some((parent, _)) = dir.rsplit_once('/') {
                    assert!(may_hold_sessions(agent, parent), "{agent:?} {parent}");
                    dir = parent;
                }
                assert!(may_hold_sessions(agent, ""));
            }
        }
        for dir in [
            "proj/s1/tool-results/deeper",
            "proj/memory/x",
            "proj/s1/other/subagents",
        ] {
            assert!(!may_hold_sessions(Agent::ClaudeCode, dir), "{dir}");
        }
        for dir in ["worktrees", "log", "plugins/sessions"] {
            assert!(!may_hold_sessions(Agent::Codex, dir), "{dir}");
        }
        let ag = group(
            Agent::Antigravity,
            [
                "brain/s1/.system_generated/logs/transcript_full.jsonl",
                "brain/s1/.system_generated/logs/transcript.jsonl",
                "brain/s1/.system_generated/logs/chunks/transcript_full/00000000.jsonl",
                "brain/s1/.system_generated/steps/4/output.txt",
                "brain/s1/.system_generated/subagents/s2.json",
                "brain/s1/.system_generated/subagents/orphan.json",
                "brain/s2/.system_generated/logs/transcript_full.jsonl.zst",
                "brain/missing/.system_generated/steps/2/output.txt",
                "conversation_summaries.db",
            ],
            |f| *f,
        );
        assert_eq!(ag.sessions.len(), 2);
        for file in ag
            .sessions
            .iter()
            .flat_map(|s| s.files().copied().collect::<Vec<_>>())
        {
            let mut dir = file;
            while let Some((parent, _)) = dir.rsplit_once('/') {
                assert!(may_hold_sessions(Agent::Antigravity, parent), "{parent}");
                dir = parent;
            }
        }
        let SessionFiles::Antigravity(s1) = &ag.sessions[0] else {
            panic!("an Antigravity session");
        };
        assert_eq!(s1.session_id, "s1");
        assert_eq!(s1.parent_session_id, None);
        assert_eq!(s1.subagent_meta, None);
        assert_eq!(
            s1.step_outputs,
            ["brain/s1/.system_generated/steps/4/output.txt"]
        );
        let SessionFiles::Antigravity(s2) = &ag.sessions[1] else {
            panic!("an Antigravity session");
        };
        assert_eq!(s2.session_id, "s2");
        assert_eq!(s2.parent_session_id.as_deref(), Some("s1"));
        assert_eq!(
            s2.subagent_meta,
            Some("brain/s1/.system_generated/subagents/s2.json")
        );
        assert_eq!(
            reasons(&ag),
            [
                (
                    "brain/missing/.system_generated/steps/2/output.txt",
                    Reason::NoMainTranscript
                ),
                (
                    "brain/s1/.system_generated/logs/chunks/transcript_full/00000000.jsonl",
                    Reason::NotATranscript
                ),
                (
                    "brain/s1/.system_generated/logs/transcript.jsonl",
                    Reason::NotATranscript
                ),
                (
                    "brain/s1/.system_generated/subagents/orphan.json",
                    Reason::NoMainTranscript
                ),
                ("conversation_summaries.db", Reason::NotATranscript),
            ]
        );
        for dir in [
            "conversations",
            "cache",
            "brain/s1/scratch",
            "brain/s1/.system_generated/logs/chunks",
            "brain/s1/.system_generated/messages",
            "brain/s1/.system_generated/steps/not-a-number",
        ] {
            assert!(!may_hold_sessions(Agent::Antigravity, dir), "{dir}");
        }
    }

    #[test]
    fn files_map_and_try_map_follow_source_order() {
        let g = claude(CLAUDE);
        let s1 = g.sessions[1].clone();
        let order: Vec<&str> = s1.files().copied().collect();
        assert_eq!(
            order,
            [
                "proj/s1.jsonl",
                "proj/s1/subagents/agent-a.jsonl",
                "proj/s1/subagents/agent-b.jsonl",
                "proj/s1/subagents/agent-b.meta.json",
                "proj/s1/subagents/workflows/wf-1/agent-w.jsonl",
                "proj/s1/subagents/workflows/wf-1/agent-w.meta.json",
                "proj/s1/tool-results/a0.txt",
                "proj/s1/tool-results/toolu_1.txt",
            ]
        );
        let mut visited = Vec::new();
        let lengths = s1.as_ref().map(|f| {
            visited.push(*f);
            f.len()
        });
        assert_eq!(visited, order);
        assert_eq!(
            lengths.files().copied().collect::<Vec<_>>(),
            order.iter().map(|f| f.len()).collect::<Vec<_>>()
        );

        let mut tried = Vec::new();
        let failed = s1.try_map(|f| {
            tried.push(f);
            if f.ends_with(".meta.json") {
                Err(f)
            } else {
                Ok(())
            }
        });
        assert_eq!(failed.unwrap_err(), "proj/s1/subagents/agent-b.meta.json");
        assert_eq!(tried, order[..4]);
    }

    #[test]
    fn kai_layouts_group_and_prune_non_session_dirs() {
        let files = [
            "audit-atlas/sessions/hunt-abc/runs/1/arms/agent/events.jsonl",
            "audit-atlas/sessions/hunt-abc/runs/1/arms/agent/agent.json",
            "audit-atlas/sessions/hunt-abc/runs/1/arms/agent/result.json",
            "audit-atlas/baseline/src/main.rs",
            "burst123/runs/2/result/dsh/run/events.jsonl.zst",
            "burst123/runs/2/result/dsh/run/agent.json",
            "standalone-run/events.jsonl",
            "orphan-dir/agent.json",
        ];
        let g = group(Agent::Kai, files, |f| *f);
        assert_eq!(g.sessions.len(), 3);
        for file in g
            .sessions
            .iter()
            .flat_map(|s| s.files().copied().collect::<Vec<_>>())
        {
            let mut dir = file;
            while let Some((parent, _)) = dir.rsplit_once('/') {
                assert!(may_hold_sessions(Agent::Kai, parent), "kai {parent}");
                dir = parent;
            }
        }
        assert!(!may_hold_sessions(Agent::Kai, "audit-atlas/baseline"));
        assert!(!may_hold_sessions(Agent::Kai, "audit-atlas/repro"));
        assert!(!may_hold_sessions(Agent::Kai, ".git"));
        assert!(!may_hold_sessions(Agent::Kai, "node_modules"));
        assert_eq!(
            reasons(&g),
            [
                ("audit-atlas/baseline/src/main.rs", Reason::NotATranscript),
                ("orphan-dir/agent.json", Reason::NoMainTranscript),
            ]
        );
    }
}
