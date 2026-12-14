//! The rows a session derives into, the inputs it is derived from, and the
//! rules every transcript format shares.
//!
//! Implements the prompt-cycle model from spec §2: a cycle is one human prompt
//! plus everything until the next human prompt. Sidechain traffic attaches to
//! the enclosing cycle but is tallied separately. How a prompt, a call or a
//! result looks in a transcript is the business of the format adapters
//! (`crate::adapters`); the rollups below (`finish`) are the same for all.

use std::collections::{BTreeMap, HashMap, HashSet};

use serde::Serialize;
use serde_json::Value;

use crate::format::FormatSummary;
use crate::util::sha256_hex;

pub const IDLE_THRESHOLD_MS: i64 = 30 * 60 * 1000;
pub const AGENT_CLAUDE_CODE: &str = "claude-code";
pub const AGENT_CODEX: &str = "codex";
pub const AGENT_ANTIGRAVITY: &str = "antigravity";
pub const AGENT_KAI: &str = "kai";
/// The CLI enqueues/dequeues *every* prompt internally (observed passthrough
/// p99 ≈ 88ms); only a dequeue whose matching enqueue waited longer than this
/// means the prompt actually sat in the queue behind agent work.
pub const QUEUE_WAIT_THRESHOLD_MS: i64 = 2_000;
pub const TOOL_CATEGORY_MAP_VERSION: &str = "3";
pub const DENIAL_PATTERNS_VERSION: &str = "1";

/// Pattern list v1 (spec §4.1: false negatives acceptable, false positives not).
pub(crate) const DENIAL_PATTERNS: &[&str] = &[
    "has been denied",
    "was denied",
    "denied by the Claude Code auto mode classifier",
    "The user doesn't want to proceed",
    "User rejected",
    "user declined",
];

pub(crate) const INTERRUPT_MARKER: &str = "[Request interrupted by user";

/// Tool → category map v3 (spec §4.1; version recorded in the manifest).
/// v3 adds Antigravity tools; Claude Code and Codex names map as in v2.
pub fn tool_category(name: &str) -> &'static str {
    if name.starts_with("mcp__") || name.starts_with("mcp_") {
        return "mcp";
    }
    // Codex namespaced tools: `<namespace>.<name>`
    if let Some((namespace, _)) = name.split_once('.') {
        return match namespace {
            "collaboration" => "agent",
            "web" => "web",
            "tool_search" => "search",
            _ => "other",
        };
    }
    match name {
        // Codex
        "exec_command" | "exec" | "write_stdin" | "wait" | "shell" | "local_shell" => "exec",
        "apply_patch" => "edit",
        "view_image" => "read",
        // Antigravity
        "read_file" => "read",
        "edit_file" | "write_file" => "edit",
        "run_command" | "manage_task" => "exec",
        "search_web" => "web",
        "invoke_subagent" | "send_message" | "manage_subagents" | "define_subagent" | "swarm" => {
            "agent"
        }
        // Claude Code
        "Read" | "NotebookRead" | "LS" | "ListMcpResourcesTool" | "ReadMcpResourceTool" => "read",
        "Edit" | "Write" | "MultiEdit" | "NotebookEdit" => "edit",
        "Bash" | "BashOutput" | "KillShell" | "KillBash" => "exec",
        "Grep" | "Glob" | "ToolSearch" => "search",
        "Task" | "Agent" | "Workflow" | "SendMessage" | "ListAgents" | "TaskOutput"
        | "TaskStop" => "agent",
        "WebFetch" | "WebSearch" => "web",
        // Kai / dsh
        "read" => "read",
        "edit" | "write" => "edit",
        "bash" => "exec",
        "grep" | "glob" | "find" => "search",
        "subagent" | "wait_agent" | "list_agents" | "job_output" | "kill_agent" => "agent",
        _ => "other",
    }
}

// ---------------------------------------------------------------------------
// Row structs (Serialize so fixtures can snapshot them as JSON)
// ---------------------------------------------------------------------------

/// Where a row came from: the transcript line that defines it. Byte offsets
/// index the raw file bytes, never decoded text; for a zstd-compressed file,
/// the bytes it decompresses to.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Provenance {
    /// The [`TranscriptFile::path`] the line was read from.
    pub source_path: String,
    /// 1-based physical line number in that file.
    pub source_line: i64,
    /// Byte range of the line, end exclusive, including its terminator.
    pub byte_start: i64,
    pub byte_end: i64,
}

/// Input grindstone read but could not use or did not expect, aggregated
/// per session by kind and detail, with the first occurrence as evidence.
/// Unknown or malformed input is reported here instead of disappearing; the
/// kinds are listed in [`crate::diagnostics`].
#[derive(Debug, Serialize)]
pub struct DiagnosticRow {
    pub session_id: String,
    pub kind: &'static str,
    /// Error class (`syntax`, `data`, `eof`), entry type, field path,
    /// version, or empty.
    pub detail: String,
    pub count: i64,
    #[serde(flatten)]
    pub first: Provenance,
    /// `warning` (rows may be missing or wrong) | `info`
    pub severity: &'static str,
}

#[derive(Debug, Serialize)]
pub struct SessionRow {
    pub session_id: String,
    pub project: String,
    /// `claude-code` | `codex`
    pub agent: &'static str,
    /// The thread that spawned or forked this one (Codex); Claude Code keeps
    /// subagents inside their parent session instead.
    pub parent_session_id: Option<String>,
    pub cwd: Option<String>,
    pub git_branch: Option<String>,
    pub entrypoint: Option<String>,
    pub cli_version: Option<String>,
    pub start_ts: i64,
    pub end_ts: i64,
    pub is_complete: bool,
    pub models: Vec<String>,
    pub n_cycles: i32,
    pub n_api_calls: i32,
    pub n_tool_calls: i32,
    pub n_tool_errors: i32,
    pub n_denials: i32,
    pub n_retries: i32,
    pub n_sidechains: i32,
    pub n_interrupted_cycles: i32,
    pub tokens_input: i64,
    pub tokens_output: i64,
    pub tokens_cache_read: i64,
    pub tokens_cache_write: i64,
    pub tokens_thinking: i64,
    pub files_touched: i32,
    pub wall_ms: i64,
    pub sum_agent_active_ms: i64,
    /// Count of *other* sessions active during this session's span; filled in
    /// by the scanner once all spans are known.
    pub overlap_sessions: i32,
    /// Claude Code's own running totals from its `cost-state` entries, as
    /// declared by the CLI (never recomputed here); null without one.
    pub declared: DeclaredCost,
    /// The adapter that read the session and how its CLI versions fit the
    /// adapter's verified range (see [`FormatSummary`]).
    pub format_adapter: &'static str,
    pub format_fit: &'static str,
}

/// What a session's main transcript declares in `cost-state` entries. Each
/// Claude Code process counts from zero since its `startTime`, so a resumed
/// session holds several runs: every field is its maximum within a run,
/// summed over runs (`declared_process_runs` says how many).
#[derive(Clone, Debug, Default, Serialize)]
pub struct DeclaredCost {
    pub declared_process_runs: Option<i32>,
    pub declared_cost_usd: Option<f64>,
    pub declared_cost_has_unknown_model: Option<bool>,
    pub declared_api_ms: Option<i64>,
    pub declared_api_ms_without_retries: Option<i64>,
    pub declared_tool_ms: Option<i64>,
    pub declared_duration_ms: Option<i64>,
    pub declared_lines_added: Option<i64>,
    pub declared_lines_removed: Option<i64>,
    /// Every run's last `cost-state` comes after the last response of that
    /// run, so the totals are final: true; a response after it: false (the
    /// totals miss it); null without a `cost-state`. A response is in the run
    /// with the latest `startTime` at or before its timestamp; one before
    /// every `startTime` is in none, and the totals miss it too.
    pub declared_cost_final: Option<bool>,
}

/// One subagent transcript of a session and where it attaches.
#[derive(Debug, Serialize)]
pub struct SubagentRow {
    pub session_id: String,
    /// `agentId` of its entries, else the file stem without `agent-`.
    pub agent_id: String,
    pub cycle_id: Option<String>,
    /// `spawn_tool_call` (its meta names the spawning tool call) |
    /// `first_timestamp` (cycle active at its first entry) | `none`
    pub attribution: &'static str,
    pub spawn_tool_call_id: Option<String>,
    pub parent_agent_id: Option<String>,
    pub agent_type: Option<String>,
    /// Workflow run directory for agents under `subagents/workflows/<run>/`.
    pub workflow: Option<String>,
    pub spawn_depth: Option<i32>,
    pub finished: Option<bool>,
    pub start_ts: Option<i64>,
    pub end_ts: Option<i64>,
    pub n_api_calls: i32,
    pub n_tool_calls: i32,
    pub n_tool_errors: i32,
    pub tokens_input: i64,
    pub tokens_output: i64,
    pub tokens_cache_read: i64,
    pub tokens_cache_write: i64,
    pub tokens_thinking: i64,
    /// The spawn description from `meta.json`, only with `include_text`.
    pub description: Option<String>,
    pub source_path: String,
    pub meta_path: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct CycleRow {
    pub cycle_id: String,
    pub session_id: String,
    pub prompt_id: String,
    pub prompt_ts: i64,
    pub prompt_kind: &'static str, // chat | slash_command | queued
    pub prompt_chars: i64,
    pub prompt_sha256: String,
    pub first_response_ms: Option<i64>,
    pub agent_active_ms: i64,
    pub human_dwell_ms: Option<i64>,
    pub n_api_calls: i32,
    pub n_tool_calls: i32,
    pub n_tool_errors: i32,
    pub n_denials: i32,
    pub n_retries: i32,
    pub n_sidechains: i32,
    pub sidechain_tool_calls: i32,
    pub interrupted: bool,
    pub tokens_input: i64,
    pub tokens_output: i64,
    pub tokens_cache_read: i64,
    pub tokens_cache_write: i64,
    pub tokens_thinking: i64,
    pub files_touched: i32,
    pub files_retouched: i32,
    pub ended_by: &'static str, // next_prompt | interrupt | session_end
    /// The prompt entry.
    #[serde(flatten)]
    pub source: Provenance,
}

#[derive(Debug, Serialize)]
pub struct ApiCallRow {
    pub request_id: String,
    pub session_id: String,
    pub cycle_id: Option<String>,
    pub ts: i64,
    pub model: String,
    pub effort: Option<String>,
    pub service_tier: Option<String>,
    pub speed: Option<String>,
    pub stop_reason: String,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_write_tokens: i64,
    pub cache_write_1h_tokens: i64,
    pub cache_write_5m_tokens: i64,
    pub thinking_tokens: i64,
    pub n_tool_uses: i32,
    pub n_text_blocks: i32,
    /// Streamed entries that carried this request.
    pub n_entries: i32,
    /// The first entry of the request.
    #[serde(flatten)]
    pub source: Provenance,
    /// The response's `message.id` (Claude Code); none for Codex.
    pub message_id: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct ToolCallRow {
    pub tool_call_id: String,
    pub session_id: String,
    pub cycle_id: Option<String>,
    pub event_uuid: String,
    pub ts: i64,
    pub tool_name: String,
    pub tool_category: &'static str,
    pub is_sidechain: bool,
    pub duration_ms: Option<i64>,
    pub input_bytes: i64,
    pub result_bytes: i64,
    pub is_error: bool,
    pub is_denied: bool,
    pub is_interrupted: bool,
    pub retry_of: Option<String>,
    /// The entry holding the `tool_use` block.
    #[serde(flatten)]
    pub source: Provenance,
    /// The working directory the call ran in, as the transcript states it.
    /// Claude Code: the `cwd` of the entry holding the `tool_use` (it follows
    /// a Bash `cd`). Codex: the `cwd` of the item that reports how the call
    /// ended (a `file://` URI there, given as its path), else of the turn's
    /// `turn_context`, else of `session_meta`.
    pub cwd: Option<String>,
    /// The exit status the transcript states for the call, None where it
    /// states none. Claude Code: `Exit code N` opening the text of an error
    /// result (Bash); a result without error carries no status, and it is
    /// not always 0 (a command whose exit status Claude Code interprets, such
    /// as `grep` finding nothing, is not an error). Codex: the `exit_code` of
    /// the item that reports how the call ended.
    pub exit_code: Option<i32>,
    /// sha256 of the call's input: a JSON input (Claude Code `tool_use.input`,
    /// Codex `function_call.arguments` that parse as JSON) in the form of
    /// [`crate::util::canonical_json`], any other string (a custom tool's
    /// free text) as its UTF-8 bytes. None when the call has no input field.
    pub input_sha256: Option<String>,
    /// sha256 of the whole result text as UTF-8: Claude Code the result's
    /// string content or its text blocks joined by `\n` (images do not
    /// count), or the bytes of the file the CLI moved the output to; Codex
    /// the output text. None without a result, and when the whole text is
    /// not at hand (`result_source = missing`).
    pub result_sha256: Option<String>,
    /// Where the whole result text is: `transcript`; `file` when the CLI
    /// moved the output to `<session>/tool-results/` and that file was among
    /// the session's files; `missing` when it was not, and the transcript
    /// holds only a preview. None without a result.
    pub result_source: Option<&'static str>,
}

#[derive(Debug, Serialize)]
pub struct FileTouchRow {
    pub session_id: String,
    pub cycle_id: Option<String>,
    pub ts: i64,
    pub path_sha256: String,
    /// Raw path, only populated with `--include-text` (spec §4.5).
    pub path: Option<String>,
    pub ext: Option<String>,
    pub op: &'static str, // delta | snapshot
    #[serde(flatten)]
    pub source: Provenance,
}

/// One file a tool call showed the agent, and which of its lines: a Claude
/// Code `Read`, or a shell command that prints a file (`cat`, `sed -n`,
/// `head`, `tail`, `nl`) in a Claude Code `Bash` call or a Codex command
/// item. A command that prints several files or line ranges gives a row for
/// each. Only calls that returned without an error count; what a command
/// line does not name itself (a variable, a glob, a loop, output sent to a
/// file or through `grep`) is not a row. See [`crate::reads`].
#[derive(Debug, Serialize)]
pub struct FileReadRow {
    /// The call that read: a `tool_calls.tool_call_id`, or the id of a
    /// command item a Codex code-mode script ran (no `tool_calls` row;
    /// `tool_inputs` lists it as `nested`).
    pub tool_call_id: String,
    pub session_id: String,
    pub cycle_id: Option<String>,
    /// When the call was made; for a nested Codex command item, when the
    /// item was written.
    pub ts: i64,
    pub is_sidechain: bool,
    /// What read the file: `Read` (Claude Code's tool) or the command,
    /// `cat` | `sed` | `head` | `tail` | `nl`.
    pub reader: &'static str,
    /// sha256 of the path as [`FileReadRow::path`] would give it.
    pub path_sha256: String,
    /// The file, only with `include_text`: a `Read`'s `file_path` as
    /// written (absolute), a command's path resolved against the directory
    /// the command ran in, `.` and `..` segments removed. Nothing is looked
    /// up on disk, so links stay as written; a relative path stays relative
    /// when the transcript names no working directory.
    pub path: Option<String>,
    pub ext: Option<String>,
    /// What came back: `text` (lines of the file); `unchanged` (Claude Code
    /// answered that the file has not changed since the session last read
    /// it, and returned no content); any other `toolUseResult.type` of a
    /// `Read` as written (`image`). A command's rows are `text`.
    pub kind: String,
    /// The lines, 1-based and inclusive. `line_end` None with a
    /// `line_start`: to the end of the file. Both None: the transcript does
    /// not say which lines (`tail -n 20`, bytes, an image), or, with
    /// `lines_from = result`, the result held no line.
    pub line_start: Option<i64>,
    pub line_end: Option<i64>,
    /// How many lines the file has, where the result states it.
    pub file_lines: Option<i64>,
    /// Where the lines are known from: `result` (the tool's own record of
    /// what it returned), `numbered` (the line numbers the result text
    /// carries), `input` (what the call asks for: the file may end before
    /// `line_end`, and an `unchanged` read returned none of them). None
    /// without lines.
    pub lines_from: Option<&'static str>,
    /// The call asks for the whole file, not a part of it: a `Read` without
    /// `offset` and `limit`, `cat f`, `nl f`. What came back can be less
    /// (Claude Code returns no more than its line limit).
    pub whole_file: bool,
    /// The entry holding the call; for Codex the command item.
    #[serde(flatten)]
    pub source: Provenance,
}

/// One text a transcript line carries (`include_text` only): a message
/// text, a thinking block or a tool result. Message texts have a `role`.
/// The kinds and how each format maps onto them are listed in the README
/// (*Texts and tool inputs*).
#[derive(Debug, Serialize)]
pub struct TextRow {
    pub event_uuid: String,
    pub seq: i32,
    pub session_id: String,
    pub cycle_id: Option<String>,
    pub ts: i64,
    /// `prompt` (the human prompt that opens a cycle) | `user_text` |
    /// `assistant_text` | `thinking` | `tool_result` | `persisted_output`
    /// (the whole output the CLI moved to `tool-results/`, whose provenance
    /// is that file), in subagent transcripts with a `sidechain_` prefix; Codex also `message`, `agent_message` and
    /// `transcript_segment`.
    pub kind: String,
    pub text: String,
    #[serde(flatten)]
    pub source: Provenance,
    /// The role of the message the text belongs to, as the transcript names
    /// it: `user` | `assistant` | `developer` | `system`, `agent` for Codex
    /// messages between agents. None for thinking and tool results, which
    /// are not messages.
    pub role: Option<String>,
    /// Claude Code: the text's index in `message.content`. None for string
    /// content and for Codex, where a record's text parts form one text.
    pub block: Option<i32>,
    /// A Codex `response_item/message` repeating the text of an
    /// `item_completed` message of the same rollout (same role and text,
    /// paired in file order): one message, written as two records.
    pub is_copy: bool,
    /// Copied from the parent thread's history into a forked Codex thread;
    /// such rows belong to no cycle of this session.
    pub is_inherited: bool,
    /// A tool result's call (`tool_use_id`, Codex `call_id`): the
    /// `tool_call_id` of `tool_calls` and `tool_inputs`. None for other kinds.
    pub tool_call_id: Option<String>,
}

/// The input of one tool call as the transcript writes it (`include_text`
/// only): a Claude Code `tool_use` block, a Codex `function_call` or
/// `custom_tool_call`, or a Codex `item_completed` tool item. Results,
/// outputs and diffs are not inputs and never appear here.
#[derive(Debug, Serialize)]
pub struct ToolInputRow {
    /// `tool_use.id`, a Codex `call_id`, or an item's `id` (an item that
    /// reports on a call carries that call's id).
    pub tool_call_id: String,
    pub session_id: String,
    pub cycle_id: Option<String>,
    pub event_uuid: String,
    pub ts: i64,
    /// The name `tool_calls` gives the tool; `mcp__<server>__<tool>` for an
    /// MCP item. None for command and file-change items, which name none.
    pub tool_name: Option<String>,
    /// The shape the input is written in: `tool_use` | `function_call` |
    /// `custom_tool_call` | `command_execution` | `mcp_tool_call` |
    /// `file_change`.
    pub wire: &'static str,
    /// The tool's name as written: `name`, an MCP item's `tool`.
    pub wire_name: Option<String>,
    /// An item without a call of its own in the transcript (Codex writes a
    /// call before the item reporting on it): it ran inside another call, a
    /// code-mode `exec` script, and no `tool_calls` row counts it. Its
    /// command output is a `tool_result` text with its id.
    pub nested: bool,
    /// Copied from the parent thread's history into a forked Codex thread;
    /// no `tool_calls` row counts it either.
    pub is_inherited: bool,
    /// Claude Code: the `tool_use` block's index in `message.content`.
    pub block: Option<i32>,
    /// The shell command, readable: Claude Code `Bash` `command`, Codex
    /// `exec_command` `cmd`, the script of a command item's
    /// `<shell> -c|-lc <script>` argv. None for other tools.
    pub command: Option<String>,
    /// The directory a Codex command runs in: `exec_command` `workdir`, a
    /// command item's `cwd` (written as a `file://` URI, given as its path).
    /// None where the input names none.
    pub workdir: Option<String>,
    /// A string input as the string itself, any other value as its JSON
    /// text exactly as the line holds it. None for file changes.
    pub input: Option<String>,
    /// A file change's paths (the keys of its `changes`), sorted.
    pub paths: Vec<String>,
    /// How a Codex tool item ended, as the item reports it: a command's
    /// `exit_code`, an item's `duration` in milliseconds. None for calls,
    /// whose outcome `tool_calls` holds.
    pub exit_code: Option<i32>,
    pub duration_ms: Option<i64>,
    #[serde(flatten)]
    pub source: Provenance,
}

/// Where the texts and tool inputs of one record sit: what all their rows
/// repeat.
pub(crate) struct At<'a> {
    pub session_id: &'a str,
    pub cycle_id: Option<String>,
    pub event_uuid: String,
    pub ts: i64,
    pub inherited: bool,
    pub source: &'a Provenance,
}

impl At<'_> {
    /// The same record's place with another provenance: a text that comes
    /// from a file the record names.
    pub(crate) fn with_source<'b>(&'b self, source: &'b Provenance) -> At<'b> {
        At {
            session_id: self.session_id,
            cycle_id: self.cycle_id.clone(),
            event_uuid: self.event_uuid.clone(),
            ts: self.ts,
            inherited: self.inherited,
            source,
        }
    }

    pub(crate) fn text(
        &self,
        texts: &mut Vec<TextRow>,
        kind: &str,
        role: Option<&str>,
        block: Option<usize>,
        text: String,
    ) {
        self.push(texts, kind, role, block, None, text);
    }

    /// A tool result's text, with the call it answers.
    pub(crate) fn tool_result(
        &self,
        texts: &mut Vec<TextRow>,
        kind: &str,
        block: Option<usize>,
        tool_call_id: &str,
        text: String,
    ) {
        self.push(texts, kind, None, block, Some(tool_call_id), text);
    }

    fn push(
        &self,
        texts: &mut Vec<TextRow>,
        kind: &str,
        role: Option<&str>,
        block: Option<usize>,
        tool_call_id: Option<&str>,
        text: String,
    ) {
        texts.push(TextRow {
            event_uuid: self.event_uuid.clone(),
            seq: texts.len() as i32,
            session_id: self.session_id.to_string(),
            cycle_id: self.cycle_id.clone(),
            ts: self.ts,
            kind: kind.to_string(),
            text,
            source: self.source.clone(),
            role: role.map(String::from),
            block: block.map(|b| b as i32),
            is_copy: false,
            is_inherited: self.inherited,
            tool_call_id: tool_call_id.map(String::from),
        });
    }

    pub(crate) fn tool_input(&self, tool_call_id: String, wire: &'static str) -> ToolInputRow {
        ToolInputRow {
            tool_call_id,
            session_id: self.session_id.to_string(),
            cycle_id: self.cycle_id.clone(),
            event_uuid: self.event_uuid.clone(),
            ts: self.ts,
            tool_name: None,
            wire,
            wire_name: None,
            nested: false,
            is_inherited: self.inherited,
            block: None,
            command: None,
            workdir: None,
            input: None,
            paths: Vec::new(),
            exit_code: None,
            duration_ms: None,
            source: self.source.clone(),
        }
    }
}

#[derive(Debug, Default, Serialize)]
pub struct SessionOutput {
    pub session_id: String,
    pub project: String,
    pub session: Option<SessionRow>,
    pub cycles: Vec<CycleRow>,
    pub api_calls: Vec<ApiCallRow>,
    pub tool_calls: Vec<ToolCallRow>,
    pub file_touches: Vec<FileTouchRow>,
    pub file_reads: Vec<FileReadRow>,
    pub texts: Vec<TextRow>,
    pub tool_inputs: Vec<ToolInputRow>,
    pub subagents: Vec<SubagentRow>,
    pub diagnostics: Vec<DiagnosticRow>,
    /// Which adapter read the session and how its CLI versions fit it.
    pub format: FormatSummary,
    pub skipped_lines: u64,
    pub unknown_types: BTreeMap<String, u64>,
    /// Per-subagent-file bookkeeping for manifest source rows, in input order.
    pub sub_stats: Vec<SubagentStats>,
}

#[derive(Debug, Serialize)]
pub struct SubagentStats {
    pub path: String,
    pub rows_emitted: u64,
    pub skipped_lines: u64,
}

// ---------------------------------------------------------------------------
// Sessionizer internals
// ---------------------------------------------------------------------------

pub(crate) struct CycleAcc {
    pub(crate) prompt_id: String,
    pub(crate) cycle_id: String,
    pub(crate) prompt_ts: i64,
    pub(crate) prompt_kind: &'static str,
    pub(crate) prompt_chars: i64,
    pub(crate) prompt_sha256: String,
    pub(crate) first_response_ts: Option<i64>,
    pub(crate) last_ts: i64,
    pub(crate) interrupted: bool,
    pub(crate) n_sidechains: i32,
    pub(crate) sidechain_tool_calls: i32,
    /// (tool_name, target_key) -> tool_call index of last *errored* call,
    /// for the retry_of linkage rule (§4.1).
    pub(crate) last_error_by_target: HashMap<(String, String), usize>,
    pub(crate) source: Provenance,
}

/// One physical line of a transcript and its position in the file.
pub(crate) struct Line<'a> {
    pub(crate) no: i64,
    pub(crate) start: usize,
    pub(crate) end: usize,
    pub(crate) bytes: &'a [u8],
}

/// Lines split on `\n`, each keeping its terminator in `start..end`.
pub(crate) fn lines(content: &[u8]) -> impl Iterator<Item = Line<'_>> {
    let (mut pos, mut no) = (0usize, 0i64);
    std::iter::from_fn(move || {
        if pos >= content.len() {
            return None;
        }
        let rest = &content[pos..];
        let len = rest
            .iter()
            .position(|&b| b == b'\n')
            .map_or(rest.len(), |i| i + 1);
        no += 1;
        let line = Line {
            no,
            start: pos,
            end: pos + len,
            bytes: &rest[..len],
        };
        pos += len;
        Some(line)
    })
}

pub(crate) fn provenance(path: &str, line: &Line) -> Provenance {
    Provenance {
        source_path: path.to_string(),
        source_line: line.no,
        byte_start: line.start as i64,
        byte_end: line.end as i64,
    }
}

/// A whole file as one piece of evidence: line 1, every byte.
pub(crate) fn whole_file(path: &str, bytes: &[u8]) -> Provenance {
    Provenance {
        source_path: path.to_string(),
        source_line: 1,
        byte_start: 0,
        byte_end: bytes.len() as i64,
    }
}

pub(crate) fn error_class(e: &serde_json::Error) -> &'static str {
    match e.classify() {
        serde_json::error::Category::Io => "io",
        serde_json::error::Category::Syntax => "syntax",
        serde_json::error::Category::Data => "data",
        serde_json::error::Category::Eof => "eof",
    }
}

/// One transcript file held in memory. `path` is provenance only (it names
/// the file in source bookkeeping and synthetic ids); a session's identity is
/// the `session_id` of its [`SessionInput`], never a path. `bytes` may be
/// zstd-compressed (see [`crate::compression`]).
#[derive(Clone, Copy, Debug)]
pub struct TranscriptFile<'a> {
    pub path: &'a str,
    pub bytes: &'a [u8],
}

/// One subagent transcript and its `agent-<id>.meta.json`, if the CLI wrote
/// one, held as `F`: bytes in a [`SubagentInput`], whatever a caller
/// attached to the paths in a [`crate::layout::Grouping`].
#[derive(Clone, Copy, Debug)]
pub struct Subagent<F> {
    pub transcript: F,
    pub meta: Option<F>,
}

/// One subagent transcript and its `agent-<id>.meta.json` in memory.
pub type SubagentInput<'a> = Subagent<TranscriptFile<'a>>;

/// Everything needed to derive one session. Derivation reads only these
/// bytes; it never touches the filesystem.
#[derive(Clone, Copy, Debug)]
pub struct SessionInput<'a> {
    pub session_id: &'a str,
    pub project: &'a str,
    /// The main transcript, `<project>/<session>.jsonl` in a Claude home.
    pub transcript: TranscriptFile<'a>,
    /// Subagent transcripts (`<session>/subagents/**/agent-*.jsonl`), the
    /// current CLI's storage for sidechain traffic, in a stable order.
    pub subagents: &'a [SubagentInput<'a>],
    /// The files below `<project>/<session>/tool-results/`, each named by its
    /// path: outputs the CLI moved out of the transcript. A result whose
    /// output was moved is matched to its file by name.
    pub tool_results: &'a [TranscriptFile<'a>],
    /// Also produce `texts` and `tool_inputs` rows and the raw paths of file
    /// touches and file reads.
    pub include_text: bool,
}

/// Session-level facts gathered while reading a transcript, whatever its format.
pub(crate) struct Envelope<'a> {
    pub session_id: &'a str,
    pub project: &'a str,
    pub agent: &'static str,
    pub parent_session_id: Option<String>,
    pub cwd: Option<String>,
    pub git_branch: Option<String>,
    pub entrypoint: Option<String>,
    pub cli_version: Option<String>,
    pub models: Vec<String>,
    pub start_ts: Option<i64>,
    pub end_ts: Option<i64>,
    pub declared: DeclaredCost,
}

/// Post-passes and rollups shared by every transcript format: interrupted
/// tool calls, retouched files, cycle and session rollups.
pub(crate) fn finish(
    out: &mut SessionOutput,
    cycles: &[CycleAcc],
    touch_entry_idx: &[usize],
    env: Envelope,
) {
    let session_id = env.session_id;
    out.session_id = session_id.to_string();
    out.project = env.project.to_string();
    for a in &mut out.api_calls {
        if a.stop_reason.is_empty() {
            a.stop_reason = "unknown".into();
        }
    }

    // ---- post-pass: interrupted tool calls (no result + interrupted cycle) ----
    let interrupted_cycles: HashSet<&str> = cycles
        .iter()
        .filter(|c| c.interrupted)
        .map(|c| c.cycle_id.as_str())
        .collect();
    for tc in &mut out.tool_calls {
        if tc.duration_ms.is_none()
            && tc.result_source.is_none()
            && tc
                .cycle_id
                .as_deref()
                .is_some_and(|c| interrupted_cycles.contains(c))
        {
            tc.is_interrupted = true;
        }
    }

    // ---- post-pass: files_retouched ----
    // A file counts as retouched for the cycle where a touch has *another*
    // touch of the same file ≥2 parsed-entries later in this session (§4.3).
    let mut touches_by_path: HashMap<&str, Vec<(usize, usize)>> = HashMap::new(); // sha -> (entry_idx, touch_idx)
    for (i, ft) in out.file_touches.iter().enumerate() {
        touches_by_path
            .entry(ft.path_sha256.as_str())
            .or_default()
            .push((touch_entry_idx[i], i));
    }
    let mut retouched_by_cycle: HashMap<String, HashSet<String>> = HashMap::new();
    for (sha, idxs) in &touches_by_path {
        for (k, (eidx, tidx)) in idxs.iter().enumerate() {
            let has_later = idxs[k + 1..].iter().any(|(e2, _)| *e2 >= eidx + 2);
            if has_later {
                if let Some(cid) = &out.file_touches[*tidx].cycle_id {
                    retouched_by_cycle
                        .entry(cid.clone())
                        .or_default()
                        .insert(sha.to_string());
                }
            }
        }
    }
    let mut touched_by_cycle: HashMap<&str, HashSet<&str>> = HashMap::new();
    for ft in &out.file_touches {
        if let Some(cid) = &ft.cycle_id {
            touched_by_cycle
                .entry(cid.as_str())
                .or_default()
                .insert(ft.path_sha256.as_str());
        }
    }

    // ---- rollups: cycles ----
    let mut per_cycle_api: HashMap<&str, Vec<&ApiCallRow>> = HashMap::new();
    for a in &out.api_calls {
        if let Some(cid) = &a.cycle_id {
            per_cycle_api.entry(cid.as_str()).or_default().push(a);
        }
    }
    let mut per_cycle_tools: HashMap<&str, Vec<&ToolCallRow>> = HashMap::new();
    for t in &out.tool_calls {
        if let Some(cid) = &t.cycle_id {
            per_cycle_tools.entry(cid.as_str()).or_default().push(t);
        }
    }

    let n = cycles.len();
    for (i, c) in cycles.iter().enumerate() {
        let api = per_cycle_api
            .get(c.cycle_id.as_str())
            .map_or(&[][..], |v| v);
        let tools = per_cycle_tools
            .get(c.cycle_id.as_str())
            .map_or(&[][..], |v| v);
        let next_prompt_ts = cycles.get(i + 1).map(|nc| nc.prompt_ts);
        let human_dwell_ms = next_prompt_ts.and_then(|np| {
            let d = (np - c.last_ts).max(0);
            (d <= IDLE_THRESHOLD_MS).then_some(d)
        });
        out.cycles.push(CycleRow {
            cycle_id: c.cycle_id.clone(),
            session_id: session_id.to_string(),
            prompt_id: c.prompt_id.clone(),
            prompt_ts: c.prompt_ts,
            prompt_kind: c.prompt_kind,
            prompt_chars: c.prompt_chars,
            prompt_sha256: c.prompt_sha256.clone(),
            first_response_ms: c.first_response_ts.map(|t| (t - c.prompt_ts).max(0)),
            agent_active_ms: (c.last_ts - c.prompt_ts).max(0),
            human_dwell_ms,
            n_api_calls: api.len() as i32,
            n_tool_calls: tools.iter().filter(|t| !t.is_sidechain).count() as i32,
            n_tool_errors: tools.iter().filter(|t| t.is_error).count() as i32,
            n_denials: tools.iter().filter(|t| t.is_denied).count() as i32,
            n_retries: tools.iter().filter(|t| t.retry_of.is_some()).count() as i32,
            n_sidechains: c.n_sidechains,
            sidechain_tool_calls: c.sidechain_tool_calls,
            interrupted: c.interrupted,
            tokens_input: api.iter().map(|a| a.input_tokens).sum(),
            tokens_output: api.iter().map(|a| a.output_tokens).sum(),
            tokens_cache_read: api.iter().map(|a| a.cache_read_tokens).sum(),
            tokens_cache_write: api.iter().map(|a| a.cache_write_tokens).sum(),
            tokens_thinking: api.iter().map(|a| a.thinking_tokens).sum(),
            files_touched: touched_by_cycle
                .get(c.cycle_id.as_str())
                .map_or(0, |s| s.len() as i32),
            files_retouched: retouched_by_cycle
                .get(c.cycle_id.as_str())
                .map_or(0, |s| s.len() as i32),
            ended_by: if c.interrupted {
                "interrupt"
            } else if i + 1 < n {
                "next_prompt"
            } else {
                "session_end"
            },
            source: c.source.clone(),
        });
    }

    // ---- rollup: session ----
    // A session needs at least one timestamped entry; without one there is
    // nothing to place in time, and the diagnostics say what was there.
    if let Some(start) = env.start_ts {
        let end = env.end_ts.unwrap_or(start);
        let all_files: HashSet<&str> = out
            .file_touches
            .iter()
            .map(|f| f.path_sha256.as_str())
            .collect();
        out.session = Some(SessionRow {
            session_id: session_id.to_string(),
            project: env.project.to_string(),
            agent: env.agent,
            parent_session_id: env.parent_session_id,
            cwd: env.cwd,
            git_branch: env.git_branch,
            entrypoint: env.entrypoint,
            cli_version: env.cli_version,
            start_ts: start,
            end_ts: end,
            is_complete: true, // scanner may flip for still-growing files
            models: env.models,
            n_cycles: out.cycles.len() as i32,
            n_api_calls: out.api_calls.len() as i32,
            n_tool_calls: out.tool_calls.iter().filter(|t| !t.is_sidechain).count() as i32,
            n_tool_errors: out.tool_calls.iter().filter(|t| t.is_error).count() as i32,
            n_denials: out.tool_calls.iter().filter(|t| t.is_denied).count() as i32,
            n_retries: out
                .tool_calls
                .iter()
                .filter(|t| t.retry_of.is_some())
                .count() as i32,
            n_sidechains: out.cycles.iter().map(|c| c.n_sidechains).sum(),
            n_interrupted_cycles: out.cycles.iter().filter(|c| c.interrupted).count() as i32,
            tokens_input: out.api_calls.iter().map(|a| a.input_tokens).sum(),
            tokens_output: out.api_calls.iter().map(|a| a.output_tokens).sum(),
            tokens_cache_read: out.api_calls.iter().map(|a| a.cache_read_tokens).sum(),
            tokens_cache_write: out.api_calls.iter().map(|a| a.cache_write_tokens).sum(),
            tokens_thinking: out.api_calls.iter().map(|a| a.thinking_tokens).sum(),
            files_touched: all_files.len() as i32,
            wall_ms: (end - start).max(0),
            sum_agent_active_ms: out.cycles.iter().map(|c| c.agent_active_ms).sum(),
            overlap_sessions: 0, // filled by the scanner
            declared: env.declared,
            format_adapter: "", // filled by the format check
            format_fit: "",
        });
    }
}

pub(crate) fn make_touch(
    session_id: &str,
    cycle_id: Option<String>,
    ts: i64,
    path: &str,
    op: &'static str,
    include_text: bool,
    source: &Provenance,
) -> FileTouchRow {
    FileTouchRow {
        session_id: session_id.to_string(),
        cycle_id,
        ts,
        path_sha256: sha256_hex(path.as_bytes()),
        path: include_text.then(|| path.to_string()),
        ext: std::path::Path::new(path)
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase()),
        op,
        source: source.clone(),
    }
}

/// Normalized retry target (§4.1): same file for file tools, same trimmed
/// command for Bash/run_command, else the full input JSON.
pub(crate) fn normalized_target(name: &str, input: Option<&Value>, input_json: &str) -> String {
    let from_key = |k: &str| {
        input
            .and_then(|i| i.get(k))
            .and_then(Value::as_str)
            .map(str::to_string)
    };
    match name {
        "Bash" | "bash" => from_key("command")
            .map(|c| c.trim().to_string())
            .unwrap_or_else(|| input_json.to_string()),
        "run_command" => from_key("CommandLine")
            .map(|c| c.trim().to_string())
            .unwrap_or_else(|| input_json.to_string()),
        _ => from_key("file_path")
            .or_else(|| from_key("notebook_path"))
            .or_else(|| from_key("path"))
            .or_else(|| from_key("Path"))
            .unwrap_or_else(|| input_json.to_string()),
    }
}

pub(crate) fn trim_ascii(b: &[u8]) -> &[u8] {
    let start = b
        .iter()
        .position(|c| !c.is_ascii_whitespace())
        .unwrap_or(b.len());
    let end = b
        .iter()
        .rposition(|c| !c.is_ascii_whitespace())
        .map_or(start, |e| e + 1);
    &b[start..end]
}
