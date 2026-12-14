# grindstone

Turns Claude Code session transcripts (`~/.claude/projects/**/*.jsonl`),
Codex rollouts (`~/.codex/sessions/**/rollout-*.jsonl[.zst]`),
Antigravity conversations (`~/.gemini/antigravity/brain/<id>/.system_generated/logs/transcript_full.jsonl[.zst]`),
and Kai microVM agent sessions (`kai-agent-session/1` `events.jsonl[.zst]`)
into a Parquet metrics dataset. The tables and the manifest described below are
the contract, versioned by `SCHEMA_VERSION` in `src/tables.rs`; schema_version
1.9.0 extends 1.0.0 additively.

Two crates: the library `kombuse-grindstone` (Rust crate name `grindstone`,
this directory) derives rows and Arrow record batches from transcript bytes,
and `kombuse-grindstone-cli` (`cli/`) builds the `grindstone` binary on top of
it, with discovery, the Parquet files, the manifest and the checks.

## Install and quickstart

Prebuilt binaries (Linux `x86_64` and macOS `aarch64`) are published on [GitHub Releases](https://github.com/KombuseLabs/kombuse/releases) with `SHA256SUMS.txt` and work with [`cargo-binstall`](https://github.com/cargo-bins/cargo-binstall):

```sh
cargo binstall kombuse-grindstone-cli
# or build from crates.io:
cargo install kombuse-grindstone-cli
# or build from a local checkout of this repository:
cargo install --path grindstone/cli
```

Try it on the bundled synthetic fixture without touching your own sessions:

```sh
grindstone scan --agent claude-code --root grindstone/tests/fixtures/projects --out ./demo
grindstone check --agent claude-code --root grindstone/tests/fixtures/projects --out ./demo
```

Query the resulting Parquet tables directly (for example with DuckDB, PyArrow,
or [`grndreport`](../grndreport)):

```sh
python3 -c '
import pyarrow.parquet as pq
t = pq.read_table("demo/facts/tool_calls", columns=["tool_name", "is_error"])
print(t.group_by("tool_name").aggregate([("is_error", "sum")]).sort_by([("is_error_sum", "descending")]))
'
```

## Commands

```
grindstone scan   [--agent claude-code|codex|antigravity|kai] [--root DIR] [--out ./out]
                  [--since 30d] [--project <slug>]... [--glob <pattern>]...
                  [--include-text] [--force]
grindstone check  [--agent ...] [--root DIR] [--out ./out]   # manifest/hash/schema integrity
grindstone export --root DIR --out FILE [--audit-slug SLUG] [--glob <pattern>]...
                  [--no-scratchpad] [--json]                 # single-file lossless archive
grindstone enrich | stats                                    # v0 stubs, exit 2
```

`--root` defaults to `~/.claude/projects`, `~/.codex` with `--agent codex`,
`~/.gemini/antigravity` with `--agent antigravity`, or `~/.local/share/kai/bursts`
with `--agent kai`. Repeatable `--glob <pattern>` selects transcripts by relative
path below `--root` (`*`, `?`, `[...]`, `**`; leading `/`, `..`, and malformed
classes are rejected fail-closed). For `--agent kai`, `--glob` discovers matching
transcripts in any layout and attaches sibling `agent.json`/`result.json` and
ancestor `burst.json`/`manifest.json`; for other agents it filters sessions while
keeping subagents and sidecar files attached.
A dataset holds one tool's transcripts; scan each into its own `--out` and
union them when reading (the `sessions.agent` column tells them apart).

Output: `out/facts/{sessions,cycles,api_calls,tool_calls,file_touches,subagents,diagnostics,file_reads}/`
partitioned `project=<slug>/date=YYYY-MM-DD/<session-id>.parquet`, plus
`manifest.json`. Re-runs are incremental no-ops via sha256+size checkpoints;
live (still-growing) sessions are marked `is_complete = false` and re-emitted
next run.

**Data boundaries:** default `facts/` tables omit message bodies, tool inputs,
and raw file paths (recording lengths and SHA-256 hashes only), **but retain**
session identifiers, project slugs, working directories (`sessions.cwd`,
`tool_calls.cwd`), git branch names, and relative `source_path` entries in
`manifest.json`. Keep real datasets local rather than publishing them directly.
Opting into `--include-text` additionally writes `texts/` and `tool_inputs/`
(see *Texts and tool inputs*) and populates raw `path` columns on `file_touches`
and `file_reads` without redaction.

Every table has one fixed schema (`tables::Table::schema`), whatever the data.
Rows read from a transcript line end in four provenance columns:
`source_path` (the file, relative to the root), `source_line` (1-based) and
`byte_start`/`byte_end` (the line's raw bytes, end exclusive, terminator
included; of a compressed file, the decompressed bytes). `diagnostics` reports
input grindstone read but could not use — compressed files it could not
decompress (`undecodable`), malformed lines (by error class), unknown entry
types, modeled entries without a timestamp, tool results without their tool
call — and where a transcript
differs from the format its adapter was verified on (see *Format versions*):
one row per session, kind and detail with a count, the first occurrence's
provenance and a `severity`, `warning` when rows may be missing or wrong
because of it, else `info`.

Format notes discovered against CLI 2.1.x logs (2026-08):

- Sidechains are no longer inline `isSidechain` entries; subagent transcripts
  live below `<slug>/<session-id>/subagents/` (workflow agents in
  `subagents/workflows/<run>/`) and are grouped into the parent session. Each
  has an `agent-<id>.meta.json` naming its agent type, depth, whether it
  finished and, unless a workflow started it, the spawning tool call
  (`toolUseId`). A subagent attaches to the cycle of that tool call, else to
  the cycle active at its first timestamp; the `subagents` table says which.
  Only `agent-*.jsonl` files there are transcripts; a workflow's
  `journal.jsonl` is not read. `src/layout.rs` holds these rules.
- An output the CLI finds too large goes to
  `<slug>/<session-id>/tool-results/<name>`; the result in the transcript is
  a `<persisted-output>` preview naming the file, and the entry's
  `toolUseResult.persistedOutputPath` names it too (Bash, CLI
  2.1.310–2.1.322). These files belong to the session (`scan` reads them and
  lists them in the manifest's sources) and are matched to the result by
  file name.
- One assistant API response spans 1–4 `assistant` entries (one per content
  block) sharing a `requestId` and a `message.id` — `api_calls` groups. Usage
  usually repeats across them but can grow (about 1% of requests, CLI 2.1.x),
  so each token field keeps its maximum.
- `api_calls.request_id` is the entries' `requestId`, else their
  `message.id`, else the entry's `uuid`: a key another reader of the same
  transcripts can deduplicate usage by (with the line offset as its last
  resort), so the two compare request by request. `message_id` holds the `message.id`. Where both ids are
  present they correspond one to one (CLI 2.1.245–2.1.322, observed 2026-11).
  Without a `requestId` are the entries Claude Code writes itself (model
  `<synthetic>`: API errors, interruptions; one entry each, with a
  `message.id` of its own) and the first entries of an Agent SDK session
  (`entrypoint` `sdk-cli`, CLI 2.1.319), which carry no `version` either and
  stream a response over two entries. Before schema 1.6 these were keyed by
  the entry `uuid`, one row per entry. An entry with neither id is reported
  as `missing_field` `assistant.requestId`.
- `cost-state` entries carry Claude Code's own running totals (cost, API and
  tool time, lines added/removed) since that process started (`startTime`).
  A resumed session holds one run per process, each counting from zero: the
  `declared_*` session columns keep each run's maximum and add the runs up
  (`declared_process_runs`). What the CLI declared, never recomputed.
  `declared_cost_final` (schema 1.9) says whether those totals cover every
  response: true when each run's last `cost-state` comes after the last
  main-transcript response of that run, false when a response follows it,
  null without a `cost-state`. A response belongs to the run with the latest
  `startTime` at or before its timestamp; one before every `startTime` is in
  no run and makes it false. cost-state entries have no timestamp of their
  own, so "after" is file order (CLI 2.1.3xx).
- A file without any timestamped entry gets no session row; its
  `diagnostics` rows are written under `date=unknown`.
- The CLI enqueues/dequeues *every* prompt (passthrough p99 ≈ 88 ms);
  `prompt_kind = queued` requires a queue wait > 2 s (threshold in manifest).
- Tool denials have a structured `toolDenialKind` on the result-carrying user
  entry, used in addition to the versioned text-pattern list.
- `tool_calls.cwd` is the `cwd` of the entry holding the `tool_use`; it
  follows a Bash `cd`, so it can differ from `sessions.cwd`.
  `tool_calls.exit_code` is stated only by an error result: Claude Code opens
  the result of a Bash command that exited non-zero with `Exit code N`
  (CLI 2.1.318–2.1.322, 2026-11). A result without error states no status,
  and it is not always 0: a command whose status Claude Code interprets
  (`grep` finding nothing) is no error. The `toolUseResult` beside a result
  has `stdout`, `stderr` and `interrupted`, no status. Commands piped into
  `tail` or `head` report the status of the last command in the pipe.
- A `Read` says on its result what came back (CLI 2.1.245–2.1.322, 2026-11).
  In a main transcript the entry carrying the result has a `toolUseResult`:
  `{type: "text", file: {filePath, content, numLines, startLine,
  totalLines}}` for text, `{type: "image", …}` for an image,
  `{type: "file_unchanged", file: {filePath}}` when the CLI answers a
  repeated read of an unchanged file with a note instead of the content, a
  string for an error. Entries of a subagent transcript carry none: there the
  result text gives the lines, each as `<number>\t<line>`, but not the
  file's length. Every `Read` result sat alone in its entry. `file_reads` is
  built on this (see *File reads*).
- `state.json` is an internal checkpoint sidecar (session spans for
  `overlap_sessions`, emitted-file tracking); `manifest.json` is the contract.
  `overlap_sessions` is computed against all known sessions at emit time;
  already-emitted rows are not retroactively updated (use `--force` to
  recompute everything).

Codex notes (rollouts of Codex 0.158–0.166, 2026-11; the module docs of
`src/codex.rs` have the details):

- One rollout is one session; its id is the first line's `session_meta`
  `payload.id`. Subagent and review threads are sessions of their own with
  `parent_session_id` set; only root sessions count towards
  `overlap_sessions`. A fork's copied parent history (records before
  `subagent_history_start_ordinal`) is skipped by the metrics; its texts and
  tool inputs are read, marked `is_inherited`.
- Each turn (`task_started` … `task_complete` / `turn_aborted`) is a cycle.
  `prompt_kind` follows the turn trigger: `chat` (composer, voice, remote),
  `automatic` (heartbeats, goals, retries), `agent`, `review` (guardian
  threads), `other` (a trigger not classified yet, also a diagnostic) or
  `unknown` (no trigger and no prompt).
- One `token_usage_record` is one api_call, keyed by its `response_id`
  (`message_id` stays null). `input_tokens` excludes the cached part
  (`cache_read_tokens`), as for Claude; `thinking_tokens` is the reasoning
  share of `output_tokens`. `token_count` snapshots and the usage copy inside
  `compacted` are not counted.
- Tool calls pair `function_call`/`custom_tool_call` with their output by
  `call_id`; MCP tools are named `mcp__<server>__<tool>`, other namespaced
  tools `<namespace>.<name>`. A code-mode `exec` script is one call in
  `tool_calls`; the tools it runs appear in `tool_inputs` only, as `nested`
  items.
- `tool_calls.cwd` and `exit_code` come from the `CommandExecution` item
  whose id is the call's (`exec_command` before code mode); without one,
  `cwd` is the turn's `turn_context.cwd`, else the session's, and
  `exit_code` is null. Inner commands of a code-mode script (0.166) are
  `CommandExecution` items with ids of their own, `cwd` and `exit_code`;
  they are no calls, so no `tool_calls` row carries them.
- `FileChange` items are the file touches, with `op` add/update/delete. An
  item reporting on a call with `status` `declined` marks it denied, `failed`
  an error, as for commands (since 0.6.0; `failed` was not seen on a
  `FileChange` in 0.158–0.166 rollouts, the reading follows
  `CommandExecution`).
- Codex has no tool for reading a file: it runs shell commands. The file
  reads are those of the `CommandExecution` items that ended well (exit
  status 0), read in the item's `cwd`, whether the item reports on an
  `exec_command` call or ran inside a code-mode script.

Antigravity notes (conversations of Antigravity 1.5.16, 2026-11; the module
docs of `src/adapters/antigravity_1_5.rs` have the details):

- Each `brain/<id>/.system_generated/logs/transcript_full.jsonl[.zst]` is one
  session keyed by `<id>`; the compact `transcript.jsonl` and `chunks/` are
  not read. Subagents are separate conversations with `parent_session_id` set
  from the parent's `brain/<parent>/.system_generated/subagents/<child>.json`
  descriptor; only root sessions count towards `overlap_sessions`.
- `transcript_full.jsonl` carries no `cwd` field. Subagents read `workspaceUris`
  from their parent-written subagent descriptor; for root conversations,
  `grindstone scan` optionally reads `workspace_uris` read-only from
  `conversation_summaries.db` (library callers may pass `AntigravityInput::cwd`;
  without one, `project` is `unknown`).
- In root sessions, `USER_INPUT` opens a cycle (`prompt_kind` `chat` or
  `slash_command`, measured on the `<USER_REQUEST>` body). Subagent sessions
  open `agent` cycles on their initial `SYSTEM_MESSAGE` and subsequent
  `[Message]` inter-agent deliveries.
- One `PLANNER_RESPONSE` is one `api_calls` row (`input_tokens` already
  excludes `cache_read_tokens`); an errored `PLANNER_RESPONSE` still counts its
  tokens (`stop_reason = error`) while its discarded `tool_calls` are not
  counted. `CHECKPOINT` entries are counted as compaction API calls
  (`stop_reason = checkpoint`).
- Executed tool calls pair with `GENERIC` steps (`step_index` `P + 1 ..= P + K`)
  across interleaved planner windows and prompts. Reused indices select the
  newest eligible planner creation time, then source order. Results following
  their planner take precedence; an unmatched earlier result can use a later
  recorded planner only when its creation time permits it. FIFO fallback is
  limited to missing indices in the same planner window. Result revisions with
  the same index and creation time contribute only their last status/output,
  preserving its source bytes; running results do not count as completed file
  reads or writes. Unmatched results remain diagnostics. Planner/API entries
  remain distinct; this does not deduplicate API usage.
  `run_command` parses `Command exited with code N.` (`exit_code`; non-zero
  marks `is_error = true`), and `exit_code == 0` commands are scanned for shell
  file reads. `read_file` produces `file_reads` rows (`reader = read_file`);
  `write_file` and `edit_file` produce `file_touches` (`add` / `update`).
- Truncated tool outputs name `.../.system_generated/steps/<step>/output.txt`;
  when that file is among the session's files, its bytes are hashed
  (`result_source = file`) and emitted as `persisted_output` under
  `--include-text`.
- Antigravity transcripts do not declare a CLI version in JSONL, so
  `cli_version` is null and `FormatCheck` reports `version_missing`.

Kai notes (`kai-agent-session/1` runs, 2026-12; `src/adapters/kai_1.rs`):

- Recognizes archived `bang` sessions (`<work>/sessions/<key>/runs/<n>/arms/<arm>/events.jsonl[.zst]`),
  raw `kai burst` storage (`<burst>/runs/<n>/result/<arm>/run/events.jsonl[.zst]`),
  and standalone run directories (`<dir>/events.jsonl[.zst]`), or any custom path
  selected via `--glob`. Automatically attaches sibling `agent.json`/`result.json`
  and ancestor `burst.json`/`manifest.json` (deduplicated in `manifest.sources`).
- Supports both inner harnesses in one stream format: Claude SDK (`assistant`,
  `user`, `stream_event`, `system/init`, `result`) and `dsh` (`session`,
  `status/step_end` per-step token usage, `tool_call`, `tool_result`, `thinking`,
  `text`, `final`). Sets `sessions.entrypoint` to the inner harness (`claude-code`
  or `dsh`) so `grndreport cohorts --by entrypoint` splits harnesses natively.
- `events.jsonl` lines currently omit wall timestamps; start/end bounds come from
  `burst.json`/`manifest.json` plus `agent.json`'s `vm.wall_ms` (recorded as one
  `info`-level `missing_timestamp` diagnostic). VM timeouts and failed arms mark
  the active cycle `interrupted = true` and emit `kai_vm_timeout` / `kai_arm_failed`.
- Top-level `artifact_outbox` events (`kai-outbox-item/1`) are modeled without
  raising `unknown_type`; non-accepted statuses emit `kai_artifact_outbox_error`,
  and `--include-text` records a compact `kind="artifact_outbox"` summary row in
  `texts`.

Tool-call hashes. `tool_calls` carries hashes, never the text, whether or not
`--include-text` is given, so repeated calls can be found:

- `input_sha256` hashes the input in canonical form: JSON (a Claude Code
  `tool_use.input`, Codex `arguments` that parse as JSON) compact, with object
  keys sorted by their UTF-8 bytes at every depth, strings and numbers as
  serde_json writes them (`util::canonical_json`); any other string (a custom
  tool's free text) as its UTF-8 bytes. Null only when a call has no input
  field; `{}` hashes as `{}`. `input_bytes` stays the length of the input as
  written, not of this form. A build of serde_json with `arbitrary_precision`
  keeps numbers as written and can hash inputs with non-integers or exponents
  differently. The hashes compare within grindstone only; they do not match
  hashes of Python's `json.dumps`, which escapes non-ASCII.
- `result_sha256` hashes the result text as UTF-8: Claude Code the string
  content or the text blocks joined by `\n`, Codex the output text. Empty
  text blocks count as blocks: before 0.6.0 leading empty blocks lost their
  separator, so hashes (and texts) of such results differ from 0.5. Images do
  not count, so results that differ only in images hash alike. Errors and
  denials are hashed too (their message). Null without a result.
- `result_source` says where the whole result text is: `transcript`; `file`
  when the CLI moved the output to `<session>/tool-results/` and that file is
  among the session's files, whose bytes are then hashed; `missing` when it
  is not and the transcript holds only a `<persisted-output>` preview, so
  `result_sha256` is null rather than the hash of a preview that differs for
  every call.

## File reads

`file_reads` (schema 1.8) has one row per file a tool call showed the agent,
with the lines where the transcript says them: what an agent looked at, how
often and where. A read is a Claude Code `Read`, or a shell command that
prints a file — `cat`, `sed -n '<a>,<b>p'`, `head`, `tail`, `nl`, alone or
piped into each other — in a Claude Code `Bash` call or a Codex command
item. Only calls that returned without an error count, and a command that
prints several files or ranges gives a row for each.

Columns: `tool_call_id`, `session_id`, `cycle_id`, `ts`, `is_sidechain`,
`reader`, `path_sha256`, `path`, `ext`, `kind`, `line_start`, `line_end`,
`file_lines`, `lines_from`, `whole_file`, provenance (the entry holding the
call; for Codex the command item).

- `tool_call_id` is the `tool_calls` row of the call, with its `ts` and
  `cycle_id`. A command a Codex code-mode script ran has no such row: the id
  is the command item's (`tool_inputs` lists it as `nested`) and `ts` is
  when the item was written.
- `reader` is `Read` or the command: `cat`, `sed`, `head`, `tail`, `nl`.
- `path` (only with `--include-text`) is the file: a `Read`'s `file_path`,
  which is absolute; a command's path resolved against the directory the
  command ran in (`tool_calls.cwd`, a Codex item's `cwd`, and the `cd`s
  earlier in the command line). `.` and `..` are resolved by name; nothing is
  looked up on disk, so links stay as written. `path_sha256` hashes that
  path, so one file hashes alike whoever read it. It equals a
  `file_touches.path_sha256` only where file history wrote the same absolute
  path: Claude Code often writes those relative to the project.
- `kind` is what came back: `text`; `unchanged` when Claude Code answered a
  repeated read with a note that the file has not changed, and no content;
  any other `toolUseResult.type` as written (`image`).
- `line_start` and `line_end` are 1-based and inclusive, as the file was
  when it was read: a later edit moves the lines, so ranges compare within a
  session and between edits, not across a file's history. `line_end` null
  with a `line_start` means to the end of the file. Both null: the
  transcript does not say which lines (`tail -n 20`, a byte count, an
  image).
- `lines_from` says how the lines are known. `result`: Claude Code's own
  record of what it returned, with `file_lines`, the file's length (both
  line columns null when it returned no line). `numbered`: the line numbers
  of the result text, in subagent transcripts. `input`: what the call asks
  for — a `Read`'s `offset` and `limit` where the result says nothing more,
  an `unchanged` read (none of them came back), every command: the file may
  end before `line_end`.
- `whole_file` says how the call asks: for the whole file (a `Read` without
  `offset` and `limit`, `cat f`, `nl f`) or for a part of it. What came back
  can be less than the file: Claude Code returns no more than its line
  limit, and `file_lines` then says how long the file is.

A command line is read only as far as it says itself which file is printed:

| read | lines |
|---|---|
| `cat f`, `nl -ba f` | 1 to the end |
| `sed -n '10,40p' f`, `'7p'`, `'5,$p'`, `'5,+3p'`, `'1,20p;40,60p'`, `-e` | as written, a row per range; a `<n>q` after them ends at n |
| `head f`, `head -n 20 f`, `head -20 f` | 1–10, 1–20 |
| `tail -n +30 f` | 30 to the end |
| `tail f`, `tail -n 20 f`, `head -c 200 f`, `head -n -5 f` | not said |
| `nl -ba f \| sed -n '10,40p'`, `cat f \| head -50`, `sed -n '100,200p' f \| head -20` | narrowed by the pipe: 10–40, 1–50, 100–119 |
| `sed -n '1,5p' a b` (numbers run on across files), `cat a b \| head -5` | not said |

`cut -c` in a pipe keeps the lines, and a `cd dir` moves the paths of the
commands after it. No row comes from: a path with a variable, a glob, braces or `~`; output
sent to a file (`cat a > b`) or through a command that drops or rewrites
lines (`grep`, `awk`, `wc`); input from a file or a here-document; `sed`
without `-n` or with anything but line ranges; `tail -f`; a command in a
loop, behind `sudo` or an assignment, or inside `bash -c '…'`; a background
command (`run_in_background`). The lines of a here-document are skipped. A
substitution (`$(…)`, backticks), a subshell or a quote that does not close
ends the reading of the command line, since text behind it could be taken
for commands. So the table misses reads rather than invent them, and a
command's rows say what it asked for, not what the file held: `sed -n
'10,400p'` of a file of 50 lines is a row 10–400.

What reads a file without printing it to the agent is not here: a search
(`Grep`, `rg`), an editor reading before it writes, a test or build
process. Checked against Claude Code 2.1.245–2.1.322 and Codex 0.158–0.166
(2026-11), where `sed -n '<a>,<b>p' <file>` and `cat <file>` are the bulk of
the command reads; `src/reads.rs` holds the rules.

## Texts and tool inputs

With `--include-text` (library: `include_text`) a session also yields the
content its transcripts carry, in two tables beside `facts/`: `texts`, one
row per text, and `tool_inputs`, one row per tool input. Reading them
never changes a fact or a metric.
Each row names the line it comes from (provenance columns), so a consumer
can attribute it to its own records without decoding the format again.

`texts` columns: `event_uuid`, `seq` (row order within the session),
`session_id`, `cycle_id`, `ts`, `kind`, `text`, provenance, then (schema
1.7) `role`, `block`, `is_copy`, `is_inherited`, `tool_call_id`.

- `role` is the role of the message the text belongs to, as the transcript
  names it: `user`, `assistant`, `developer`, `system`, or `agent` for
  messages between Codex agents. It is null for thinking and tool results,
  which are no messages; the rows with a role are the conversation.
- `block` is a Claude Code text's index in `message.content` (null for
  string content). A Codex record's text parts are one text, joined by `\n`.
- `is_copy` marks a Codex `response_item/message` whose role and text an
  `item_completed` message of the same rollout repeats (paired one to one in
  file order): Codex writes each prompt and reply both into the model's
  history and as an event. Drop these rows to see each message once; the
  history-only messages (context the app adds, a fork's inherited replies)
  are not copies.
- `is_inherited` marks rows from a fork's copied parent history; they have
  no cycle.
- `tool_call_id` names the call a `tool_result` or `persisted_output`
  answers.

| kind | role | from |
|---|---|---|
| `prompt` | user | Claude Code: each text of a `user` entry that opens a cycle. Codex: an `item_completed` `UserMessage` (older: `event_msg/user_message`) |
| `user_text` | user | Claude Code: each text of any other `user` entry: meta entries (`isMeta`), interrupt markers, continuations of a prompt, text blocks beside tool results |
| `assistant_text` | assistant | Claude Code: each non-empty `text` block of an `assistant` entry. Codex: an `item_completed` `AgentMessage` (older: `event_msg/agent_message`) |
| `thinking` | – | Claude Code `thinking` blocks; Codex `response_item/reasoning` summaries |
| `tool_result` | – | Claude Code `tool_result` blocks of known calls; Codex `*_call_output` of known calls, and the `aggregated_output` of a nested command item |
| `persisted_output` | – | Claude Code: the whole output the CLI moved to `<session>/tool-results/<name>`, when that file is among the session's files; the `tool_result` text keeps the preview. Its provenance is the file (line 1, the whole file), its `block` and `tool_call_id` those of the result |
| `message` | any | Codex `response_item/message` (user, assistant, developer, system) |
| `agent_message` | agent | Codex `response_item/agent_message` (`input_text` parts) |
| `transcript_segment` | user, assistant | Codex `realtime_item/transcript_segment` (voice) |

Subagent transcripts of Claude Code give the same kinds with a `sidechain_`
prefix, except that every `user` entry without tool results is a
`sidechain_prompt` (the agent's prompt, meta and interrupts included) and
`sidechain_user_text` is a text beside tool results there. Message texts are
never empty: an empty block, or a record whose text parts are all empty,
gives no row. Thinking and tool results keep empty texts.

`tool_inputs` columns: `tool_call_id`, `session_id`, `cycle_id`,
`event_uuid`, `ts`, `tool_name`, `wire`, `wire_name`, `nested`,
`is_inherited`, `block`, `command`, `workdir`, `input`, `paths`,
`exit_code`, `duration_ms`, provenance.

| wire | from | `input` |
|---|---|---|
| `tool_use` | Claude Code `tool_use` block (`block` its index) | `input`, its JSON text as written |
| `function_call` | Codex `response_item/function_call` | `arguments`, the string |
| `custom_tool_call` | Codex `response_item/custom_tool_call` | `input`, the string (a patch, a script) |
| `command_execution` | Codex `item_completed` `CommandExecution` | `command`, the argv's JSON text as written |
| `mcp_tool_call` | Codex `item_completed` `McpToolCall` | `arguments`, the JSON text as written |
| `file_change` | Codex `item_completed` `FileChange` | null; `paths` holds the keys of `changes` |

- An input is never a result, an output or a diff, and nothing is redacted.
- `tool_name` is the name `tool_calls` uses (`mcp__<server>__<tool>` for MCP
  items; null for command and file-change items); `wire_name` the name as
  written (`name`, an MCP item's `tool`).
- `command` is the shell command, readable: Claude Code `Bash` `command`,
  Codex `exec_command` `cmd`, and the script of a command item's
  `<shell> -c|-lc <script>` argv (the only argv shape of Codex 0.158–0.166).
  `workdir` is `exec_command`'s `workdir` or a command item's `cwd`. Codex
  0.158–0.166 writes the latter as a percent-encoded `file://` URI; both
  columns that take it, `tool_inputs.workdir` and `tool_calls.cwd`, give
  its path (a URI naming another host, or not decoding to UTF-8, stays as
  written).
- An item carries the id of the call it reports on; `nested` marks an item
  with no call of that id before it. Codex 0.158–0.166 writes a call before
  its item, and its nested items have ids `exec-<uuid>`: the tools a
  code-mode `exec` script runs, most command and MCP items of 0.166
  rollouts. No `tool_calls` row counts them; their
  `exit_code` and `duration_ms` (also set for the other items) say how they
  ended, and a nested command's output is a `tool_result` text with its id.
- Inherited inputs (`is_inherited`) have no `tool_calls` row either.

Codex text-only record types (`realtime_item/transcript_segment`,
`response_item/agent_message`) are read for `texts` only and stay outside
every metric, the session's time span included. Seen on Claude Code
2.1.245–2.1.322 and Codex 0.158.0-alpha.2–0.166.0-alpha.6 (2026-11).

## Format versions

Claude Code and Codex change their transcript formats from release to
release, so grindstone meets transcripts older or newer than the ones its
parsers were written for. Each agent has a registry of adapters
(`src/adapters/`), one per format version: a parser plus the format spec
(`FORMAT`) it was verified against on real transcripts.

| adapter | reads | verified CLI versions |
|---|---|---|
| `claude-code/2.1` | Claude Code transcripts | 2.1.245 – 2.1.322 |
| `codex/0.158` | Codex rollouts | 0.158.0-alpha.2 – 0.166.0-alpha.6 |
| `antigravity/1.5` | Antigravity conversations | 1.5.16 |
| `kai/1` | Kai microVM agent runs (`kai-agent-session/1`) | 1.0.0 |

The CLI version a transcript declares (Claude Code: `version` on its entries;
Codex: `session_meta.cli_version`) picks the adapter: the one whose verified
range holds it, else the newest one verified below it, else the oldest.
`sessions.format_adapter` names the adapter, `sessions.format_fit` how the
session's versions fit its range: `verified`, `newer`, `older` or `unknown`
(no or no parsable version); a resumed session can hold several versions.

While it reads, the adapter compares the transcript with its spec — the
entry types it reads or deliberately skips, the fields of the objects it
reads, the tag values it dispatches on, the fields it adds up — and reports
the differences as `diagnostics` rows:

| kind | severity | meaning |
|---|---|---|
| `version_older` | warning | written by a CLI older than the verified range; the format may differ in ways no check sees |
| `version_newer` | info | written by a CLI newer than the verified range; read as if unchanged |
| `version_missing`, `version_unparsable` | warning | no usable CLI version; read with the newest adapter |
| `adapter_mismatch` | warning | one session holds versions that different adapters read |
| `unknown_type` | warning | an entry type the spec does not list (skipped) |
| `unknown_field` | info, warning in usage objects | a field the spec does not list, as `<object path>.<field>` |
| `unknown_variant` | info, warning for assistant content blocks | a tag value the spec does not list, as `<path>=<value>` |
| `missing_field` | warning | a field the parser relies on is absent |
| `unexpected_value` | warning | a count that is not an integer (counted as 0) |
| `usage_not_recorded` | warning | Codex running totals grew without any `token_usage_record` (the older usage format) |

A newer CLI whose transcripts raise nothing but `version_newer` matches the
spec as far as the checks see; one that also raises the other kinds changed
its format. Checks never stop a parse. `grindstone scan` prints the findings
over the whole dataset after its summary (`warning:` / `note:` lines on
stderr), `manifest.json` keeps them (`formats`, `diagnostics`), and
`grindstone check` repeats them as warnings without failing.

When a CLI release changes its transcripts:

- Fields or types are added and mean nothing new for the rows: add their
  names to the adapter's `FORMAT` and move `verified_max` to the checked
  version.
- Something the parser reads changes meaning or place: copy the adapter
  module to one named after that release, change the copy, give its spec a
  `verified_min` of that release and append it to the registry in
  `src/adapters/mod.rs`. The old adapter keeps reading older transcripts.

Check real transcripts of the release first: scan them with `--force` and
read the findings; `tests/corpus.rs` compares two builds row for row. After
upgrading grindstone, re-scan with `--force`: unchanged sources are not read
again, so their findings come from the build that read them.

## Library

The binary is a thin layer over a library that derives everything from bytes
the caller already holds and never touches the filesystem. `layout::group`
sorts the files below a transcript root into sessions by the rules
`grindstone scan` uses, and reports every file that belongs to none:

```rust
use grindstone::{layout, session_batches, Agent, TranscriptFile};

// every file below a Claude projects root (Agent::Codex: a Codex home),
// named by its path relative to that root
let files = held.iter().map(|(path, bytes)| TranscriptFile { path, bytes });
let grouping = layout::group(Agent::ClaudeCode, files, |f| f.path);
for session in &grouping.sessions {
    let out = session.derive(false);
    let batches = session_batches(&out)?; // one arrow RecordBatch per table
}
for skipped in &grouping.unassigned {
    // skipped.reason: NotATranscript (a workflow's journal.jsonl, memory/, …),
    // NoMainTranscript, NoSubagentTranscript, DuplicatePath
}
```

A Claude Code session (`layout::ClaudeFiles`) is its main transcript plus its
subagent transcripts below `subagents/`, `subagents/workflows/<run>/`
included, each with its `meta.json`, and the files below `tool-results/`
(`SessionInput::tool_results`); a Codex session (`layout::CodexFiles`) is
one rollout plus the session id hint from its file name. `input()` gives the
`SessionInput` or `CodexInput` that `derive_session` and
`derive_codex_session` take, which a caller can also assemble itself.
`group` is generic over what a file is: group paths or store locators first,
then `map` one session's files to `TranscriptFile`s once its bytes are
loaded. `path` is provenance only (rows name it as `source_path`); the
session's identity is `session_id`, for Codex the id in the rollout.

`out.format` names the adapter that read the session and how its CLI
versions fit (`grindstone::adapters::{CLAUDE_CODE, CODEX}` list the adapters
and their specs). `is_complete` and `overlap_sessions` describe a whole
dataset, so the library leaves them at `true` and `0` for the caller to set.

With the `zstd` feature, every entry point also takes zstd-compressed bytes
(closed Codex rollouts, or a store that compresses): they are recognized by
the zstd magic bytes, not by a file name, and decompressed before parsing, so
provenance byte ranges index the decompressed bytes
(`grindstone::compression::decompress`). Without the feature, or for a corrupt
stream, the file reads as empty and the session gets an `undecodable`
warning.

A consumer that only wants the sessions below a root on disk, without the
CLI's dataset, turns on the `fs` feature (since 0.4.2). It is the one part of
the library that reads files:

```rust
use grindstone::fs::{for_each_session, DirOptions};

let opts = DirOptions { include_text: true, ..DirOptions::default() };
let report = for_each_session(root, Agent::ClaudeCode, &opts, |s| {
    // s.output: the SessionOutput; s.sources: each file read (path, length,
    // sha256 with `hash_sources`)
})?;
// report.problems: files that could not be read; their sessions are skipped
```

Files are listed and named exactly as `scan` does it (paths relative to the
root, `source_path` of every row), `projects` and `modified_since_ms`
filter, and only an unreadable root is an error. `fs::derive_dir` collects
the sessions instead; a whole Claude home with text can take gigabytes.

The library has no default features and none of the binary's dependencies
(clap, rayon, the Parquet writer); `features = ["zstd"]` reads compressed
transcripts. Up to 0.6 the binary was the library's default `cli` feature, so
consumers wrote `default-features = false`; that still builds. `grindstone::arrow` re-exports the arrow
version the batches are built with; its major follows duckdb-rs, so the
batches need no conversion between arrow versions on their way into DuckDB.

### Packaged crate

Consumers that vendor sources rather than take a git dependency use the
packaged library. `cargo package --manifest-path grindstone/Cargo.toml`
writes `target/package/grindstone-<version>.crate` holding the library
sources, this README and the LICENSE, but not the tests, fixtures, tools or
the binary's crate, and verifies that the archive builds. The crate
`version` moves with the library API, separately from `SCHEMA_VERSION`;
`grindstone-cli` carries the same version and pins the library to it, and
each packaged version is tagged `grindstone-v<version>`. Next to duckdb-rs, both requiring arrow 58,
Cargo resolves a single arrow:

```toml
duckdb = { version = "=1.10505.0", features = ["appender-arrow"] }
grindstone = { path = "vendor/grindstone-0.5.0", version = "=0.5.0", default-features = false, features = ["zstd"] }
```

`grindstone::arrow` and `duckdb::arrow` then name the same crate. duckdb-rs
1.10505 does not take Dictionary columns yet, neither in
`Appender::append_record_batch` nor in its `arrow` table function: cast the
`dict<int32,utf8>` columns to `Utf8` first (`arrow::compute::cast`).

## Tests

`cargo test --all-features` in this directory snapshot-verifies the derived
rows for invented transcripts under `tests/fixtures/` (generated by
`tools/synthetic_fixtures.py`); `cargo test` without features runs what needs
none. `cargo test` in `cli/` scans the same fixtures and pins the written
dataset (`cli/tests/snapshots/`). Regenerate snapshots of either crate with
`UPDATE_SNAPSHOTS=1` and review the diff.

`cli/tests/corpus.rs` compares this build with a baseline binary over a frozen copy
of a real `~/.claude/projects` or `~/.codex`, file for file and value for
value; see its header for the commands. Real transcripts never enter the repository; redacted
ones (via `tools/redact.py`) belong in the ignored `tests/private/`.

### SDK event envelopes and lossless archives

`adapters::sdk_stream::derive` accepts caller-owned `kai-agent-session/1`
bytes with an optional independently bound session id. This adapter was
verified against Claude 2.1.323 / SDK 0.3.323. It preserves untimed facts in a
separate `Trace` API, without changing native transcript rows or inventing
session timestamps. Sequence gaps, missing closure/results, unsupported
versions, invalid lines and identity conflicts produce diagnostics.

Assistant fragments with one message id describe one request. Final streamed
`message_delta` usage supersedes the early assistant snapshot; terminal turn
rollups are never another request. Missing final output usage stays unknown.
Tool results join by tool id, with unknown result status until observed.
Source locations are physical lines and byte intervals into the exact input.

The opt-in `event-parquet` feature exposes `event_parquet::write`, independent
of the binary, `fs` and DuckDB. It writes one `sdk-events/1` archive from explicitly
supplied sources, including binary `raw_line` for lossless recovery of malformed
JSON, invalid UTF-8 and line endings. Parsed envelope columns are nullable.
The caller supplies run/role/source identity and owns atomic publication and
private permissions. This archive includes message content; it is not an
anonymized metrics dataset. The existing native fact-table schema is unchanged.
