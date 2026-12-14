# grndreport

Reads [grindstone](../grindstone) datasets (Parquet facts plus
`manifest.json`) with DuckDB and does seven things with them:

- **report** (the default): a usage report, one analysis pass and four
  renderings of the same numbers;
- **`sessions`**: one row per session with every metric of a named,
  versioned catalog, each value with how much of what it should cover it
  holds;
- **`cohorts`**: those rows grouped (by provider, kind, project, day, or a
  label from a label file such as a study's arm), per group each metric's
  total and how the rows' values spread;
- **`tools`**: one row per tool name with the catalog's tool-call metrics
  (errors, denials, retries, repeated calls, non-zero exits, result bytes)
  and how durations and result sizes spread; pass `--split-bash` on datasets
  scanned with `grindstone scan --include-text` to split `exec` calls by
  classified shell subcommand (`<tool>:<class>`, e.g. `bash:joern_query`,
  `bash:cvc5`, `bash:cargo_test`, `bash:check_sh`);
- **`friction`**: scans archived multi-arm session directories or standalone
  `events.jsonl` transcripts in one pass for runtime friction counters,
  specialist-tool breakdowns (Joern CPG/Scala compile errors, `cvc5` dialect
  errors, multi-`CARGO_TARGET_DIR` cold rebuilds, post-hoc tool backfill,
  helper source reads, sandbox probes), `artifact_outbox` emit trajectories,
  and redacted evidence snippets (`grndreport-friction/1`);
- **`trial`**: what an agent did in one Harbor trial directory, read from
  its own transcripts (no dataset needed), as one document for a study's
  report (`grndreport-trial/1`);
- **`schema`**: checks every Parquet file against grindstone's table contract;
- **`compare`**: compares derived values with another analytics, unit by unit.

| format | for | what you get |
| --- | --- | --- |
| `text` (default) | a person at a terminal | aligned tables, sparklines, a weekday-by-hour grid |
| `md` | an agent | a Markdown digest with a glossary, stable headings and full session ids |
| `html` | a person in a browser | one self-contained file with inline SVG charts, sortable tables, light and dark |
| `json` | a program | the report struct itself, `report_version` stamped |

```
grndreport [--out ./out]... [--format text|md|html|json] [--to FILE]
           [--since 30d] [--from YYYY-MM-DD] [--to-date YYYY-MM-DD]
           [--project TEXT]... [--top N] [--pricing pricing.toml]
grndreport sessions [--out ./out]... [--since 30d] [--from ...] [--to-date ...] [--project TEXT]...
                    [--grain session|root|unit] [--metric ID]... [--pricing pricing.toml]
                    [--labels FILE]... [--sort ID] [--top N]
                    [--format md|json|long|parquet] [--to FILE] [--list-metrics]
grndreport cohorts  [the dataset and row options of sessions] [--by DIM]...
                    [--format md|json] [--to FILE]
grndreport tools    [the dataset and row options of sessions] [--split-bash] [--top N]
                    [--format md|json] [--to FILE]
grndreport friction [--session-dir DIR]... [--events FILE]... [--base-dir DIR]
                    [--format md|json] [--to FILE]
grndreport trial DIR [--nested PATH]... [--pricing pricing.toml]
                    [--format md|json] [--to FILE]
grndreport schema  [--out ./out]... [--format text|json]
grndreport compare --left SOURCE... --right SOURCE... [--left-label A] [--right-label B]
                   [--var NAME=VALUE]... [--rollup] [--top N] [--format md|json] [--to FILE]
```

```sh
grindstone scan --out ./out                      # build the dataset first
grndreport --out ./out                           # terminal summary
grndreport --out ./out -f html -o report.html    # open locally in a browser
grndreport --out ./out -f md --since 7d          # paste into an agent's context
grndreport --out ./out -f json | jq .totals
grindstone scan --agent codex --out ./out-codex
grndreport --out ./out --out ./out-codex         # Claude Code and Codex as one report
grndreport sessions --out ./out --out ./out-codex -f long -o sessions.csv
grndreport cohorts --out ./out --labels arms.csv --by label:arm --grain root
```

Exit 0 rendered, 1 usage or write error, 2 no dataset or a schema major this
reader does not understand. `schema` exits 1 when a file does not conform.

`grndreport describe --json` prints this command line as JSON
([describe](../describe), `describe/1`).

## Building and installing

Published as `kombuse-grndreport` (building the `grndreport` binary and
`grndreport` library). Prebuilt self-contained binaries (Linux `x86_64` and
macOS `aarch64`, with DuckDB compiled in) are published on
[GitHub Releases](https://github.com/KombuseLabs/kombuse/releases) with
`SHA256SUMS.txt` and work with [`cargo-binstall`](https://github.com/cargo-bins/cargo-binstall):

```sh
cargo binstall kombuse-grndreport
```

grndreport links DuckDB (the version pinned in `Cargo.toml`). When building
from a local checkout, `libduckdb-sys` downloads the prebuilt library once
into `target/` (set in the repository's `.cargo/config.toml`; the first build
needs network) and the binary finds it there by rpath, or next to itself. For a
self-contained binary built from source with DuckDB compiled in:

```sh
cargo install kombuse-grndreport --features bundled  # from crates.io (slow: builds DuckDB from source)
cargo install --path grndreport --features bundled   # from a local checkout
```

DuckDB is the default feature `duckdb`: reading datasets from Parquet,
`schema`, `compare` and the binary need it. The library builds and tests
without it (`--no-default-features`): the report, the metric catalog and
the `sessions` table then run on rows a caller hands in, such as sessions
grindstone derived in memory (`derived::dataset` over
`grindstone::SessionOutput`s, the rows a dataset holds, without Parquet).
The default feature `fs` adds `derived::from_roots`: transcript roots on
disk (a Claude Code projects root, a Codex home) read through grindstone's
`fs`, the files `grindstone scan` would read with the same `source_path`s,
straight into a dataset, one session at a time; an unreadable file becomes
a warning and leaves its session out.

## What the report contains

- **Totals**: sessions, cycles, API calls, tool calls, tokens by kind, agent
  active time against wall time, files touched.
- **Activity**: cycles per day, and cycles by weekday and local hour.
- **Projects**: ranked by agent-active time, labelled by working directory,
  the tail folded into `other`.
- **Models**: calls and tokens per model, output share.
- **Tools**: calls, share, errors, denials, retries, sidechain share, p50 and
  p90 duration per tool; totals per category.
- **Cycles**: prompt kinds, how cycles ended, and p50/p90/max/mean of first
  response, active time, human dwell, prompt length, tool calls and output
  tokens per cycle; rework and sidechain counts.
- **Friction**: error, denial, retry, interruption and rework rates; the
  tools and sessions with the most of them; stop reasons, effort, entrypoints.
- **File reads**: which files the agents were shown and where in them
  (grindstone's `file_reads`, schema 1.8): reads, files and lines, the share
  of lines read again and of reads asking for a whole file, reads per reader
  (`Read`, `cat`, `sed`, …), and the most read files, each with a strip of
  its length that shows which parts were read how often (a heatmap in HTML,
  a sparkline in text and Markdown). A dataset written before schema 1.8 has
  no such section and a note instead.
- **Sessions**: the top N by active time with enough to find the transcript.
- **Cost**: only with `--pricing`, see below.
- **Notes**: every caveat that applies (live sessions, skipped lines, unknown
  entry types, the idle threshold, unpriced models, files without the
  grindstone metadata stamp).

Tool counts come from the `tool_calls` table, so subagent (sidechain) calls
are included; the sessions table's own rollups leave them out. Time windows
(`--since`) are anchored on the dataset's coverage end, not the clock, so the
same command on the same dataset always produces the same report.

## Pricing

grindstone stores token counts without prices. To see cost, hand in
a price table in the currency and units of the provider's price list, per
million tokens:

```toml
version = "2026-09"           # recorded in the report
currency = "USD"

[models."claude-opus-5"]      # exact model id, or a prefix (longest wins)
input = 15.0
output = 75.0
cache_read = 1.5
cache_write_5m = 18.75
cache_write_1h = 30.0
```

The values above are placeholders: copy the current numbers from the
provider's price list. Models without a matching entry are listed as
unpriced in the notes and left out of the total. JSON with the same shape is
accepted too.

## Reading the numbers

- A *session* is one transcript file; a *cycle* is one human prompt and
  everything until the next.
- *Agent active* sums prompt-to-last-event time over cycles and across
  parallel sessions, so a day can hold more than 24 hours. *Wall* is a
  session's first-to-last event.
- *Human dwell* is the gap to the next prompt; gaps over the idle threshold
  (in the manifest, default 30 minutes) are excluded and counted as idle.
- *Rework* is a file edited again two or more events later in the same
  session, a deterministic proxy, not a judgment.
- Percentiles are nearest-rank. Local times use the manifest's `local_tz`.

## What a report reveals

A report is a summary, not the dataset, but it still names your projects by
working directory (with your home folder collapsed to `~`), git branches,
session ids and the machine's time zone. It never carries prompt or message
text: grindstone's facts hold none, and grndreport reads only the facts.
The file reads section names the most read files: by a hash of their path,
or by the path itself when the dataset was scanned with `--include-text`.
The HTML file makes no network requests and loads nothing from outside
itself. Write reports next to the dataset (`grindstone/out/` is gitignored)
or somewhere else outside the repository; the tests use a synthetic dataset,
so nothing of yours is needed to build or check the tool.

## Sessions and the metric catalog

`grndreport sessions` gives one row per session with the metrics of a
catalog that other analytics can read instead of deriving the same numbers
again. `--list-metrics` prints the catalog; `--metric` picks some.

Every value carries its coverage. A metric adds up *items* of one kind
(requests, tool calls, cycles, file touches, file reads, sessions): `of` is
how many
items the value should cover, `n` how many hold a value. The value is null
when items exist and none holds one (*no data*, never 0); a sum over no
items is 0; `n < of` is a partial value (*n of of*). A metric whose column
the dataset's files lack is null altogether (*n/a*) and named in the notes.
Each metric has a *mark*: `measured` (counted or read from transcript
entries), `derived` (a rule with a threshold or an approximation),
`declared` (the CLI's own statement), `priced` (counts times `--pricing`).

| id | unit | item | mark | definition |
| --- | --- | --- | --- | --- |
| `requests` | count | request | measured | API requests, one per model response as grindstone deduplicates them |
| `input_total` | tokens | request | measured | input including cache reads and writes |
| `input_uncached` | tokens | request | measured | input neither read from nor written to the cache |
| `cache_read` | tokens | request | measured | input read from the cache |
| `cache_write` | tokens | request | measured | input written to the cache (5 minute and 1 hour) |
| `output` | tokens | request | measured | output, reasoning included |
| `reasoning` | tokens | request | measured | the reasoning share of output; not additive to it |
| `tool_calls` | count | tool call | measured | tool calls, those of subagents included |
| `tool_errors` | count | tool call | measured | calls whose result is an error |
| `tool_denials` | count | tool call | measured | calls the user or a hook denied |
| `tool_retries` | count | tool call | measured | calls that retry an earlier call |
| `repeated_tool_calls` | count | tool call | measured | calls of the same tool, input and result as an earlier call of the same transcript, over the calls holding both hashes (schema 1.7) |
| `tool_nonzero_exits` | count | tool call | measured | calls whose transcript states a non-zero exit status (Claude Code: only Bash error results; Codex: every command), schema 1.7 |
| `tool_result_bytes` | bytes | tool call | measured | the results' size as the transcript holds them (a moved output counts as its preview) |
| `tool_ms` | ms | tool call | measured | call to result, over the calls with a result; parallel calls overlap |
| `prompts` | count | cycle | measured | cycles of any kind |
| `user_prompts` | count | cycle | measured | cycles a person started: `prompt_kind` chat, slash_command or queued |
| `user_days` | days | cycle | measured | distinct UTC dates with a user prompt |
| `interrupted_cycles` | count | cycle | measured | cycles the user interrupted |
| `wall_ms` | ms | session | measured | first to last event of each session; parallel sessions add up |
| `active_ms` | ms | cycle | derived | grindstone's agent active time, prompt to a cycle's last event |
| `active_ms_gap300_drop` | ms | session | derived | gaps of at most 300 s between consecutive event times, longer ones left out |
| `active_ms_gap300_cap` | ms | session | derived | every gap between consecutive event times, capped at 300 s |
| `human_dwell_ms` | ms | cycle | derived | a cycle's end to the next prompt, where grindstone has one |
| `files_touched` | files | file touch | measured | distinct files written or edited |
| `file_reads` | count | file read | measured | files shown to the agent: one per file and line range a `Read` or a shell command (`cat`, `sed -n`, `head`, `tail`, `nl`) printed |
| `files_read` | files | file read | measured | distinct files among them, by path |
| `whole_file_reads` | count | file read | measured | text reads whose call asks for the whole file, not a part of it |
| `lines_read` | lines | file read | derived | lines of the text reads that name a first and a last line; a shell command counts the lines it asks for |
| `lines_reread` | lines | file read | derived | of those, the lines an earlier read of the same file had shown the same transcript |
| `api_ms_declared` | ms | session | declared | the CLI's own API (model) time, Claude Code `cost-state`; null without one and for a subagent's transcript |
| `tool_ms_declared` | ms | session | declared | the CLI's own tool time, likewise |
| `duration_ms_declared` | ms | session | declared | the CLI's own run duration, likewise |
| `cost_declared` | USD | session | declared | the CLI's own total (Claude Code `cost-state`), null without one |
| `cost_declared_final` | USD | session | declared | `cost_declared` where it is final (every run's last `cost-state` after its last answer, grindstone 1.9) and every model had a price; null otherwise, never a stale total |
| `cost_priced` | currency | request | priced | requests priced with `--pricing`; unpriced models leave the sum |

The two gap estimates follow two conventions of session analytics: one
leaves gaps over 300 s out, the other caps them at 300 s. Their event times
here are the ones grindstone keeps (a session's start and end, prompts,
requests, tool calls and their ends, file touches), so they approximate what
a tool computes from every transcript entry. A session with a single event
time is null. On a real corpus their totals came within a few percent of
what two such tools report, and most sessions within a few percent each.
Where a session differs, the event times differ: grindstone adds the ends of
tool calls and file touches, which can bridge a long gap, but has no time
for an entry that is neither a prompt, a request nor a tool call, which a
tool reading messages, reasoning or every record has.

`user_prompts` and `user_days` count the turns a person started. A count of
user messages is another quantity: it counts user-role records, so also
injected context (Claude Code `<task-notification>`, `<ide_opened_file>`,
`<system-reminder>`; Codex `<realtime_delegation>`, `<heartbeat>`), the task
a subagent or child thread is given, and possibly a fork's copied history.
Compare them only as such.

The file read metrics (catalog 1.1) say how an agent looks at code, so that
runs can be compared on it: how much it reads, whether it asks for whole
files or for parts, and how much of what it reads it had already been shown
(`lines_reread` over `lines_read`). They are null for a dataset written
before grindstone's schema 1.8, which has no reads on record. Their items
are the reads that returned text, so an image or a read Claude Code answered
with "unchanged" counts in `file_reads` only; `n` of `lines_read` is the
reads that name their lines (`tail -n 20` and `cat` of a file of unknown
length do not). The line counts lean high: a command that asks for more
lines than the file has counts what it asks for, and lines count as read
again whatever was edited or compacted in between. "The same transcript" is
a session's own or one subagent's, each a context of its own, so the line
counts of a session's units add up to the session's. Line numbers are those
at the time of each read.

Ids are snake_case and serve as column names; a definition never changes
under its id. `metrics_version` (`major.minor`) adds a minor for a new
metric; a changed definition is a new id or a new major.

Grains: `session` (default) is a grindstone session, so a Claude Code
transcript with its subagents and a Codex thread alone (`kind` `main`,
`thread` or `child-thread`, `parent` the spawning thread). `root` folds
Codex child threads into the thread that spawned them, up to the first
ancestor in the selected data: the units of `compare --rollup`. `unit` is
one transcript file, the units of `compare` without `--rollup` and what
many transcript tools call a session: a Claude Code subagent is a row
of its own (`kind` `subagent` or `workflow-agent`, `parent` its session,
`agent_type` from its meta file), and the session's row keeps its own
transcript. Cycles (prompts) and the declared cost belong to the session's
own transcript, so a subagent row has none. A row's values, and the totals,
are computed over the items of all its sessions or transcripts, never by
adding rows, so distinct counts stay right; the totals cover every selected
session whatever the grain.

Formats: `md` (default) for an agent, with the glossary of the metrics
shown, the totals and the rows; `json` serializes `sessions::Table`
(`sessions_version`, `metrics_version`, `grain`, `dataset`, `filter`,
`pricing`, `metrics`, `totals`, `rows_total`, `rows` with
`metrics: {id: {value, n, of}}`, `notes`); `long` is CSV, one line per row
and metric: compare's columns `provider, unit, kind, parent, tag, metric,
value`, then `n, of, mark`; `parquet` writes the same long form typed
(`value` DOUBLE, `n` and `of` BIGINT) to `--to`. `compare` reads either as a
side.
`--sort ID` orders rows by a metric, highest first; `--top N` keeps the
first N rows, while the totals still cover every selected session.

## Trials

`grndreport trial DIR` reads one Harbor trial (attempt) directory, needs no
dataset and no DuckDB (the default feature `fs`), and gives one document,
`grndreport-trial/1`; a consumer records `trial_version` and
`metrics_version` with it.
It reads `DIR/agent/sessions/projects/`, the Claude Code projects root of
the agent's own config directory, and with `--nested PATH` (relative to
`DIR`, repeatable) `DIR/PATH/projects/`, a config directory of nested runs
the agent started itself (e.g. `agent/sub/claude`). `agent/trajectory.json`
is not read, and Codex trials
are not read yet. Exit 0 when the document is written, 1 for a usage or
write error, 2 when `DIR` does not exist.

```json
{ "trial_version": "grndreport-trial/1", "metrics_version": "1.3",
  "generator": "grndreport …", "grindstone": { "crate": "…", "schema": "…" },
  "trial": "DIR", "pricing": null, "metrics": [ catalog entries ],
  "agent": Block, "nested": [ Block ], "notes": [ "…" ] }
```

A `Block` per root: `root` (relative to `DIR`), `present` (a root that does
not exist is not an error: its block holds nulls), `problems` (files that
could not be read, `{path, error}`; their sessions are left out),
`sessions`, `totals` (every catalog metric over every session and subagent
of the root), `models` (per model: `requests`, `input_uncached`,
`cache_read`, `cache_write`, `output`, `reasoning`, `cost_priced`), `tools`
(the rows of `grndreport tools`), `time` (`wall_ms`, `active_ms`,
`tool_ms`, `api_ms_declared`, `tool_ms_declared`, `duration_ms_declared`:
model time is the CLI's own API time, grindstone does not time requests)
and `units` (the `sessions` table at grain `unit`). Every value is a
Measure, `{value, n, of}`, null where the transcripts cannot say it, never
0; `metrics` gives each one's unit, item and mark. The declared cost of a
trial is `cost_declared_final`. A change of a key's meaning or shape is a
new major of `trial_version`; additions are not.

## Tool calls

`repeated_tool_calls` finds calls an agent made again with the same
result: same tool, same `input_sha256`, same `result_sha256` as an earlier
call of the same transcript (a session's own, or one subagent's, since each
is a context of its own), in time order. A call without both hashes holds
no value: a dataset from before grindstone's schema 1.7, or an output the
CLI moved away whose file is gone (`result_source = missing`); `n of of`
says how many calls could be judged. Identical calls are candidates, not
proof of waste: a command run again after an edit elsewhere may rightly
return the same.

`tool_nonzero_exits` counts what the transcript states. Claude Code states
an exit status only by opening a Bash error result with `Exit code N`, so a
non-zero exit it does not call an error (`grep` finding nothing) is not
counted; Codex states the status of every command item, but not of a
code-mode `exec` script as a whole.

`grndreport tools` gives one row per tool name over the selected sessions,
subagents' calls included: every catalog metric over tool calls, computed by
the catalog's definitions over that tool's calls, and `duration_ms` (call to
result, nearest-rank spread over the calls with a result, and its total) and
`result_bytes` (spread). Rows are ordered by calls; `--top N` keeps the
first N. `--format json` serializes `tools::Tools` (`tools_version`).

## Labels and cohorts

`--labels FILE` (repeatable, `sessions` and `cohorts`) attaches what only
the consumer knows about a session: a study's arm, task or trial, a cohort,
an environment. A label file is CSV with a header or JSON. In CSV the first
column names what a line matches and the others are label keys:

```
session,arm,task
3f1c0a52-0000-4000-8000-00000000000a,control,t1
```

The first column is `session` (a session id), `unit` (a transcript's stem:
a session id, `agent-<id>`, a Codex thread id), `project` (grindstone's
project slug) or `cwd` (a prefix of the session's working directory, at a
path boundary). An empty cell sets no label. JSON holds the same as
`{"session": {"<id>": {"arm": "control"}}, "cwd": {...}}`. A row takes the
labels of every entry that matches it, the more specific winning key by
key: `project`, then `cwd` (longer prefixes over shorter), then `session`,
then `unit`; a later file wins at the same level. At grain `root` a row has
its root's labels, at grain `unit` a subagent its session's and its own.
The row's `labels` are in the JSON, and in the long form's `tag` as
`key=value` joined by `;`.

`grndreport cohorts --by DIM` (repeatable) groups the rows of the sessions
table at the chosen grain by `provider`, `kind`, `project` (its label),
`git_branch`, `entrypoint`, `cli_version`, `agent_type`, `day` (the UTC date
a row starts on) or `label:<key>`; without `--by` every row is one group. A
row without a value for a dimension (no such label, no branch) falls into
the group where it is null, and a note counts them. Per group and metric:

- `total`: the metric over the items of all the group's rows, computed like
  one row, so distinct counts stay distinct and coverage is the group's;
- `per_row`: how the rows' values spread: `n` rows holding a value of `of`,
  `min`, `p50`, `p90`, `p99`, `max` (nearest rank) and `mean`, every one
  null where no row holds a value.

Groups are ordered by their number of rows, then by key. `--format json`
serializes `cohorts::Cohorts` (`cohorts_version`, `metrics_version`,
`grain`, `by`, `groups` with `key`, `rows` and `metrics: {id: {total,
per_row}}`, `totals`, `notes`); `md` gives a table of totals and one table
of spreads per metric.

## Schema check

`grndreport schema --out DIR` groups each table's files by their column
layout and checks every layout against `grindstone::tables::Table::schema()`,
the contract of the grindstone this build links: a column `missing`,
`unexpected`, of another `type`, or `nullable` where the contract says it is
never null is an error; a file `required` where the contract allows nulls is
a note. Each file's `grindstone.schema_version` stamp counts: a file of an
older minor lacks the columns added since, which are `absent`, and a file of
a newer minor has columns this build does not know, which are `newer`; both
are notes. A file without a stamp, or stamped with the contract's own
version, is held to the contract strictly.

## Comparing with another analytics

`grndreport compare` reduces both sides to the same long form, one row per
value, and compares the values unit by unit:

| column | meaning |
| --- | --- |
| `provider` | `claude-code` or `codex` |
| `unit` | what both sides can name: a Claude Code transcript file by its stem (the session id, or `agent-<id>` for a subagent), a Codex thread by its id |
| `kind` | `main`, `subagent`, `workflow-agent`, `thread`, `child-thread`, ... |
| `parent` | the unit a subagent or child thread belongs to |
| `tag` | an optional label one-sided and differing units are broken down by |
| `metric` | `requests`, `input_total` (input including cache reads and writes), `input_uncached`, `cache_read`, `cache_write`, `output`, `reasoning`, `tool_calls`, `tool_errors` |
| `value` | a number, or null when the side does not know it |

A side is grindstone dataset directories (built in: usage from
`api_calls` and tool counts from `tool_calls`, each row placed by its
`source_path`; `.jsonl.zst` sources are tagged `zst`), one long-form `.csv`
(with a header; empty fields are null, other columns ignored, as
`grndreport sessions -f long` writes it) or `.parquet` file, or one `.sql`
file that leaves a view or table named `units` with those columns. A
`sessions` file at grain `unit` matches a dataset side unit for unit, one
at grain `root` a dataset side compared with `--rollup`; at grain `session`
a Claude Code session holds its subagents, which the dataset side counts as
units of their own. The SQL runs in
DuckDB, so it can `ATTACH` a SQLite or DuckDB database or read Parquet;
`${name}` in it is replaced by `--var name=value`, which keeps machine paths
out of the file. Units that share a key on one side are summed and reported as
merged. `--rollup` compares per parent instead, so subagents and child threads
count towards the session that started them.

The output lists, per provider, how many units both sides hold and what only
one side has (by kind and tag), then per metric how many compared units are
equal or higher on either side, the sums over the compared units and over each
whole side, which kinds differ, and the units that differ most.

## Contract

`--format json` serializes the `Report` struct; `report_version` bumps on any
breaking change to its shape. The reader accepts any grindstone dataset with
schema major 1 and refuses others. Columns are looked up by name and cast, so
dictionary encoding, integer widths and missing optional columns are all
fine; only `session_id` is required. Files of one layout are read in chunks
and streamed, so memory follows the chunk rather than the corpus: grindstone
writes a file per session and table, and DuckDB keeps state per file it reads.
`compare --format json` serializes `CompareReport` (`compare_version`).
`sessions --format json` serializes `sessions::Table` (`sessions_version`,
and `metrics_version` for the catalog), `cohorts --format json`
`cohorts::Cohorts` (`cohorts_version`). The metrics read only the rows of a
`Dataset`, not DuckDB; `derived::dataset` makes one from grindstone's
`SessionOutput`s.

Tests: `cargo test --release` builds small synthetic datasets in a temporary
directory and checks totals, rankings, filters, pricing, every renderer, HTML
escaping and the schema gate of the report, the schema check against the
contract, the comparison's unit, value and rollup counts, and the
`sessions` values against hand-computed ones, coverage of missing values
and columns, every renderer, the long form read back by `compare`, and
labels and cohorts (precedence, group totals over items, spreads), and
repeated calls, non-zero exits and the tools table on calls with hashes.
`tests/trial.rs` reads a trial directory made of grindstone's fixtures (an
agent root, a nested run, a nested root that is not there, a trial that is
not there) and checks that models and tools add up to the totals.
`tests/derived.rs` derives grindstone's synthetic fixtures
(`grindstone/tests/fixtures`) in memory and checks the table at every grain,
and, with DuckDB, that the same sessions written as Parquet and read back
give the same table value for value. `tests/reads.rs` checks the file read
metrics and the report's file reads section on those fixtures, against
values counted by hand, from memory and from Parquet, and that a dataset
from before schema 1.8 gives null, not zero. `cargo test --release
--no-default-features` runs what needs no DuckDB.

### Untimed SDK trace evidence

`trace::summarize` consumes the SDK adapter's `Trace` without a timestamped
session row, filesystem scan, Parquet roundtrip or DuckDB. `sdk-trace/1`
projects tool calls/errors, API calls, Read-tool calls, four request token
counters and unknown tool duration using the existing `Measure` rules.
`tool_calls` and `tool_errors` retain the catalog meanings; `file_reads` in
this projection means observed Read-tool invocations, including failed attempts,
not proof of successful access. Token field names match the SDK source rather
than the native dataset's shorter catalog aliases. No inferred skill benefit,
quality grade, retry count or timing is supplied.

The summary separates source capture state, records seen/parsed and per-metric
`value/n/of`. Partial capture can contain usable observations but cannot prove
absence; empty incomplete sources yield unknown counts. Contributors remain in
a separate local map, and final streamed usage is attributed to its source line.
This additive API leaves the historical timestamp-required `derived::dataset`
contract unchanged for existing consumers.
