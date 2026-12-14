//! Arrow record batches for the dataset tables, built from derived rows.
//!
//! Every table has one fixed schema (spec §4), defined below next to the code
//! that fills it, so a column's name, type, nullability and value can not
//! drift apart. `utf8 dict` columns are Dictionary(Int32, Utf8); timestamps
//! are Timestamp(ms, UTC). New columns are appended after the existing ones.
//! Writing batches as Parquet is the CLI's job (`parquet_io`); library
//! consumers can hand them to any Arrow sink.

use std::sync::Arc;

use arrow::array::{
    ArrayRef, BooleanArray, DictionaryArray, Float64Array, Int32Array, Int64Array, ListBuilder,
    StringArray, StringBuilder, TimestampMillisecondArray,
};
use arrow::datatypes::{DataType, Field, Int32Type, Schema, SchemaRef, TimeUnit};
use arrow::error::ArrowError;
use arrow::record_batch::RecordBatch;

use crate::session::{
    ApiCallRow, CycleRow, DiagnosticRow, FileReadRow, FileTouchRow, Provenance, SessionOutput,
    SessionRow, SubagentRow, TextRow, ToolCallRow, ToolInputRow,
};

type Result<T> = std::result::Result<T, ArrowError>;

pub const SCHEMA_VERSION: &str = "1.9.0";
pub const GENERATOR_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Tables written below `facts/`; the content tables ([`CONTENT_TABLES`],
/// opt-in) live beside them.
pub const FACT_TABLES: &[&str] = &[
    "sessions",
    "cycles",
    "api_calls",
    "tool_calls",
    "file_touches",
    "subagents",
    "diagnostics",
    "file_reads",
];

/// Tables of transcript content, written only with `include_text`, each in
/// its own directory beside `facts/`.
pub const CONTENT_TABLES: &[&str] = &["texts", "tool_inputs"];

/// Every table of the dataset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Table {
    Sessions,
    Cycles,
    ApiCalls,
    ToolCalls,
    FileTouches,
    Subagents,
    Diagnostics,
    FileReads,
    Texts,
    ToolInputs,
}

impl Table {
    pub const ALL: [Table; 10] = [
        Table::Sessions,
        Table::Cycles,
        Table::ApiCalls,
        Table::ToolCalls,
        Table::FileTouches,
        Table::Subagents,
        Table::Diagnostics,
        Table::FileReads,
        Table::Texts,
        Table::ToolInputs,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Table::Sessions => "sessions",
            Table::Cycles => "cycles",
            Table::ApiCalls => "api_calls",
            Table::ToolCalls => "tool_calls",
            Table::FileTouches => "file_touches",
            Table::Subagents => "subagents",
            Table::Diagnostics => "diagnostics",
            Table::FileReads => "file_reads",
            Table::Texts => "texts",
            Table::ToolInputs => "tool_inputs",
        }
    }

    /// Whether the table holds transcript content (`include_text` only).
    pub fn is_content(self) -> bool {
        matches!(self, Table::Texts | Table::ToolInputs)
    }

    /// The table's directory, relative to the dataset: `facts/<name>` for
    /// the fact tables, `<name>` for the content tables.
    pub fn dir(self) -> String {
        if self.is_content() {
            self.name().to_string()
        } else {
            format!("facts/{}", self.name())
        }
    }

    /// The table's fixed schema; every batch of the table has exactly it.
    pub fn schema(self) -> SchemaRef {
        match self {
            Table::Sessions => schema_of(&session_columns()),
            Table::Cycles => schema_of(&cycle_columns()),
            Table::ApiCalls => schema_of(&api_call_columns()),
            Table::ToolCalls => schema_of(&tool_call_columns()),
            Table::FileTouches => schema_of(&file_touch_columns()),
            Table::Subagents => schema_of(&subagent_columns()),
            Table::Diagnostics => schema_of(&diagnostic_columns()),
            Table::FileReads => schema_of(&file_read_columns()),
            Table::Texts => schema_of(&text_columns()),
            Table::ToolInputs => schema_of(&tool_input_columns()),
        }
    }
}

// ---------------------------------------------------------------------------
// Column specs: one field plus how to fill it from a row slice
// ---------------------------------------------------------------------------

type Build<R> = Box<dyn Fn(&[R]) -> ArrayRef>;

struct Column<R> {
    field: Field,
    build: Build<R>,
}

fn dict_type() -> DataType {
    DataType::Dictionary(Box::new(DataType::Int32), Box::new(DataType::Utf8))
}

fn ts_type() -> DataType {
    DataType::Timestamp(TimeUnit::Millisecond, Some("UTC".into()))
}

impl<R: 'static> Column<R> {
    fn new(name: &str, data_type: DataType, nullable: bool, build: Build<R>) -> Self {
        Column {
            field: Field::new(name, data_type, nullable),
            build,
        }
    }
    fn utf8(name: &str, get: fn(&R) -> &str) -> Self {
        Self::new(
            name,
            DataType::Utf8,
            false,
            Box::new(move |rows| Arc::new(StringArray::from_iter_values(rows.iter().map(get)))),
        )
    }
    fn utf8_opt(name: &str, get: fn(&R) -> Option<&str>) -> Self {
        Self::new(
            name,
            DataType::Utf8,
            true,
            Box::new(move |rows| Arc::new(rows.iter().map(get).collect::<StringArray>())),
        )
    }
    fn dict(name: &str, get: fn(&R) -> &str) -> Self {
        Self::new(
            name,
            dict_type(),
            false,
            Box::new(move |rows| {
                Arc::new(
                    rows.iter()
                        .map(|r| Some(get(r)))
                        .collect::<DictionaryArray<Int32Type>>(),
                )
            }),
        )
    }
    fn dict_opt(name: &str, get: fn(&R) -> Option<&str>) -> Self {
        Self::new(
            name,
            dict_type(),
            true,
            Box::new(move |rows| {
                Arc::new(rows.iter().map(get).collect::<DictionaryArray<Int32Type>>())
            }),
        )
    }
    fn i32(name: &str, get: fn(&R) -> i32) -> Self {
        Self::new(
            name,
            DataType::Int32,
            false,
            Box::new(move |rows| Arc::new(Int32Array::from_iter_values(rows.iter().map(get)))),
        )
    }
    fn i64(name: &str, get: fn(&R) -> i64) -> Self {
        Self::new(
            name,
            DataType::Int64,
            false,
            Box::new(move |rows| Arc::new(Int64Array::from_iter_values(rows.iter().map(get)))),
        )
    }
    fn i64_opt(name: &str, get: fn(&R) -> Option<i64>) -> Self {
        Self::new(
            name,
            DataType::Int64,
            true,
            Box::new(move |rows| Arc::new(rows.iter().map(get).collect::<Int64Array>())),
        )
    }
    fn i32_opt(name: &str, get: fn(&R) -> Option<i32>) -> Self {
        Self::new(
            name,
            DataType::Int32,
            true,
            Box::new(move |rows| Arc::new(rows.iter().map(get).collect::<Int32Array>())),
        )
    }
    fn f64_opt(name: &str, get: fn(&R) -> Option<f64>) -> Self {
        Self::new(
            name,
            DataType::Float64,
            true,
            Box::new(move |rows| Arc::new(rows.iter().map(get).collect::<Float64Array>())),
        )
    }
    fn bool_opt(name: &str, get: fn(&R) -> Option<bool>) -> Self {
        Self::new(
            name,
            DataType::Boolean,
            true,
            Box::new(move |rows| Arc::new(rows.iter().map(get).collect::<BooleanArray>())),
        )
    }
    fn ts_opt(name: &str, get: fn(&R) -> Option<i64>) -> Self {
        Self::new(
            name,
            ts_type(),
            true,
            Box::new(move |rows| {
                Arc::new(
                    rows.iter()
                        .map(get)
                        .collect::<TimestampMillisecondArray>()
                        .with_timezone("UTC"),
                )
            }),
        )
    }
    fn bool(name: &str, get: fn(&R) -> bool) -> Self {
        Self::new(
            name,
            DataType::Boolean,
            false,
            Box::new(move |rows| {
                Arc::new(rows.iter().map(|r| Some(get(r))).collect::<BooleanArray>())
            }),
        )
    }
    fn ts(name: &str, get: fn(&R) -> i64) -> Self {
        Self::new(
            name,
            ts_type(),
            false,
            Box::new(move |rows| {
                Arc::new(
                    TimestampMillisecondArray::from_iter_values(rows.iter().map(get))
                        .with_timezone("UTC"),
                )
            }),
        )
    }
    fn utf8_list(name: &str, get: fn(&R) -> &[String]) -> Self {
        Self::new(
            name,
            DataType::List(Arc::new(Field::new_list_field(DataType::Utf8, true))),
            false,
            Box::new(move |rows| {
                let mut b = ListBuilder::new(StringBuilder::new());
                for r in rows {
                    for v in get(r) {
                        b.values().append_value(v);
                    }
                    b.append(true);
                }
                Arc::new(b.finish())
            }),
        )
    }
    /// The four provenance columns, appended to every row-level table.
    fn provenance(get: fn(&R) -> &Provenance) -> [Self; 4] {
        [
            Self::new(
                "source_path",
                dict_type(),
                false,
                Box::new(move |rows| {
                    Arc::new(
                        rows.iter()
                            .map(|r| Some(get(r).source_path.as_str()))
                            .collect::<DictionaryArray<Int32Type>>(),
                    )
                }),
            ),
            Self::new(
                "source_line",
                DataType::Int64,
                false,
                Box::new(move |rows| {
                    Arc::new(Int64Array::from_iter_values(
                        rows.iter().map(|r| get(r).source_line),
                    ))
                }),
            ),
            Self::new(
                "byte_start",
                DataType::Int64,
                false,
                Box::new(move |rows| {
                    Arc::new(Int64Array::from_iter_values(
                        rows.iter().map(|r| get(r).byte_start),
                    ))
                }),
            ),
            Self::new(
                "byte_end",
                DataType::Int64,
                false,
                Box::new(move |rows| {
                    Arc::new(Int64Array::from_iter_values(
                        rows.iter().map(|r| get(r).byte_end),
                    ))
                }),
            ),
        ]
    }
}

fn schema_of<R>(cols: &[Column<R>]) -> SchemaRef {
    Arc::new(Schema::new(
        cols.iter().map(|c| c.field.clone()).collect::<Vec<_>>(),
    ))
}

fn batch_of<R>(cols: Vec<Column<R>>, rows: &[R]) -> Result<RecordBatch> {
    let schema = schema_of(&cols);
    let arrays = cols.iter().map(|c| (c.build)(rows)).collect();
    RecordBatch::try_new(schema, arrays)
}

// ---------------------------------------------------------------------------
// Tables
// ---------------------------------------------------------------------------

fn session_columns() -> Vec<Column<SessionRow>> {
    type C = Column<SessionRow>;
    vec![
        C::utf8("session_id", |r| &r.session_id),
        C::utf8("project", |r| &r.project),
        C::utf8_opt("cwd", |r| r.cwd.as_deref()),
        C::utf8_opt("git_branch", |r| r.git_branch.as_deref()),
        C::dict_opt("entrypoint", |r| r.entrypoint.as_deref()),
        C::dict_opt("cli_version", |r| r.cli_version.as_deref()),
        C::ts("start_ts", |r| r.start_ts),
        C::ts("end_ts", |r| r.end_ts),
        C::bool("is_complete", |r| r.is_complete),
        C::utf8_list("models", |r| &r.models),
        C::i32("n_cycles", |r| r.n_cycles),
        C::i32("n_api_calls", |r| r.n_api_calls),
        C::i32("n_tool_calls", |r| r.n_tool_calls),
        C::i32("n_tool_errors", |r| r.n_tool_errors),
        C::i32("n_denials", |r| r.n_denials),
        C::i32("n_retries", |r| r.n_retries),
        C::i32("n_sidechains", |r| r.n_sidechains),
        C::i32("n_interrupted_cycles", |r| r.n_interrupted_cycles),
        C::i64("tokens_input", |r| r.tokens_input),
        C::i64("tokens_output", |r| r.tokens_output),
        C::i64("tokens_cache_read", |r| r.tokens_cache_read),
        C::i64("tokens_cache_write", |r| r.tokens_cache_write),
        C::i64("tokens_thinking", |r| r.tokens_thinking),
        C::i32("files_touched", |r| r.files_touched),
        C::i64("wall_ms", |r| r.wall_ms),
        C::i64("sum_agent_active_ms", |r| r.sum_agent_active_ms),
        C::i32("overlap_sessions", |r| r.overlap_sessions),
        C::i32_opt("declared_process_runs", |r| {
            r.declared.declared_process_runs
        }),
        C::f64_opt("declared_cost_usd", |r| r.declared.declared_cost_usd),
        C::bool_opt("declared_cost_has_unknown_model", |r| {
            r.declared.declared_cost_has_unknown_model
        }),
        C::i64_opt("declared_api_ms", |r| r.declared.declared_api_ms),
        C::i64_opt("declared_api_ms_without_retries", |r| {
            r.declared.declared_api_ms_without_retries
        }),
        C::i64_opt("declared_tool_ms", |r| r.declared.declared_tool_ms),
        C::i64_opt("declared_duration_ms", |r| r.declared.declared_duration_ms),
        C::i64_opt("declared_lines_added", |r| r.declared.declared_lines_added),
        C::i64_opt("declared_lines_removed", |r| {
            r.declared.declared_lines_removed
        }),
        C::dict("agent", |r| r.agent),
        C::utf8_opt("parent_session_id", |r| r.parent_session_id.as_deref()),
        C::dict("format_adapter", |r| r.format_adapter),
        C::dict("format_fit", |r| r.format_fit),
        C::bool_opt("declared_cost_final", |r| r.declared.declared_cost_final),
    ]
}

fn cycle_columns() -> Vec<Column<CycleRow>> {
    type C = Column<CycleRow>;
    let mut cols = vec![
        C::utf8("cycle_id", |r| &r.cycle_id),
        C::utf8("session_id", |r| &r.session_id),
        C::utf8("prompt_id", |r| &r.prompt_id),
        C::ts("prompt_ts", |r| r.prompt_ts),
        C::dict("prompt_kind", |r| r.prompt_kind),
        C::i64("prompt_chars", |r| r.prompt_chars),
        C::utf8("prompt_sha256", |r| &r.prompt_sha256),
        C::i64_opt("first_response_ms", |r| r.first_response_ms),
        C::i64("agent_active_ms", |r| r.agent_active_ms),
        C::i64_opt("human_dwell_ms", |r| r.human_dwell_ms),
        C::i32("n_api_calls", |r| r.n_api_calls),
        C::i32("n_tool_calls", |r| r.n_tool_calls),
        C::i32("n_tool_errors", |r| r.n_tool_errors),
        C::i32("n_denials", |r| r.n_denials),
        C::i32("n_retries", |r| r.n_retries),
        C::i32("n_sidechains", |r| r.n_sidechains),
        C::i32("sidechain_tool_calls", |r| r.sidechain_tool_calls),
        C::bool("interrupted", |r| r.interrupted),
        C::i64("tokens_input", |r| r.tokens_input),
        C::i64("tokens_output", |r| r.tokens_output),
        C::i64("tokens_cache_read", |r| r.tokens_cache_read),
        C::i64("tokens_cache_write", |r| r.tokens_cache_write),
        C::i64("tokens_thinking", |r| r.tokens_thinking),
        C::i32("files_touched", |r| r.files_touched),
        C::i32("files_retouched", |r| r.files_retouched),
        C::dict("ended_by", |r| r.ended_by),
    ];
    cols.extend(C::provenance(|r| &r.source));
    cols
}

fn api_call_columns() -> Vec<Column<ApiCallRow>> {
    type C = Column<ApiCallRow>;
    let mut cols = vec![
        C::utf8("request_id", |r| &r.request_id),
        C::utf8("session_id", |r| &r.session_id),
        C::utf8_opt("cycle_id", |r| r.cycle_id.as_deref()),
        C::ts("ts", |r| r.ts),
        C::dict("model", |r| &r.model),
        C::dict_opt("effort", |r| r.effort.as_deref()),
        C::dict_opt("service_tier", |r| r.service_tier.as_deref()),
        C::dict_opt("speed", |r| r.speed.as_deref()),
        C::dict("stop_reason", |r| &r.stop_reason),
        C::i64("input_tokens", |r| r.input_tokens),
        C::i64("output_tokens", |r| r.output_tokens),
        C::i64("cache_read_tokens", |r| r.cache_read_tokens),
        C::i64("cache_write_tokens", |r| r.cache_write_tokens),
        C::i64("cache_write_1h_tokens", |r| r.cache_write_1h_tokens),
        C::i64("cache_write_5m_tokens", |r| r.cache_write_5m_tokens),
        C::i64("thinking_tokens", |r| r.thinking_tokens),
        C::i32("n_tool_uses", |r| r.n_tool_uses),
        C::i32("n_text_blocks", |r| r.n_text_blocks),
        C::i32("n_entries", |r| r.n_entries),
    ];
    cols.extend(C::provenance(|r| &r.source));
    cols.push(C::utf8_opt("message_id", |r| r.message_id.as_deref()));
    cols
}

fn tool_call_columns() -> Vec<Column<ToolCallRow>> {
    type C = Column<ToolCallRow>;
    let mut cols = vec![
        C::utf8("tool_call_id", |r| &r.tool_call_id),
        C::utf8("session_id", |r| &r.session_id),
        C::utf8_opt("cycle_id", |r| r.cycle_id.as_deref()),
        C::utf8("event_uuid", |r| &r.event_uuid),
        C::ts("ts", |r| r.ts),
        C::utf8("tool_name", |r| &r.tool_name),
        C::dict("tool_category", |r| r.tool_category),
        C::bool("is_sidechain", |r| r.is_sidechain),
        C::i64_opt("duration_ms", |r| r.duration_ms),
        C::i64("input_bytes", |r| r.input_bytes),
        C::i64("result_bytes", |r| r.result_bytes),
        C::bool("is_error", |r| r.is_error),
        C::bool("is_denied", |r| r.is_denied),
        C::bool("is_interrupted", |r| r.is_interrupted),
        C::utf8_opt("retry_of", |r| r.retry_of.as_deref()),
    ];
    cols.extend(C::provenance(|r| &r.source));
    cols.push(C::utf8_opt("cwd", |r| r.cwd.as_deref()));
    cols.push(C::i32_opt("exit_code", |r| r.exit_code));
    cols.push(C::utf8_opt("input_sha256", |r| r.input_sha256.as_deref()));
    cols.push(C::utf8_opt("result_sha256", |r| r.result_sha256.as_deref()));
    cols.push(C::dict_opt("result_source", |r| r.result_source));
    cols
}

fn file_touch_columns() -> Vec<Column<FileTouchRow>> {
    type C = Column<FileTouchRow>;
    let mut cols = vec![
        C::utf8("session_id", |r| &r.session_id),
        C::utf8_opt("cycle_id", |r| r.cycle_id.as_deref()),
        C::ts("ts", |r| r.ts),
        C::utf8("path_sha256", |r| &r.path_sha256),
        C::utf8_opt("path", |r| r.path.as_deref()),
        C::dict_opt("ext", |r| r.ext.as_deref()),
        C::dict("op", |r| r.op),
    ];
    cols.extend(C::provenance(|r| &r.source));
    cols
}

fn file_read_columns() -> Vec<Column<FileReadRow>> {
    type C = Column<FileReadRow>;
    let mut cols = vec![
        C::utf8("tool_call_id", |r| &r.tool_call_id),
        C::utf8("session_id", |r| &r.session_id),
        C::utf8_opt("cycle_id", |r| r.cycle_id.as_deref()),
        C::ts("ts", |r| r.ts),
        C::bool("is_sidechain", |r| r.is_sidechain),
        C::dict("reader", |r| r.reader),
        C::utf8("path_sha256", |r| &r.path_sha256),
        C::utf8_opt("path", |r| r.path.as_deref()),
        C::dict_opt("ext", |r| r.ext.as_deref()),
        C::dict("kind", |r| &r.kind),
        C::i64_opt("line_start", |r| r.line_start),
        C::i64_opt("line_end", |r| r.line_end),
        C::i64_opt("file_lines", |r| r.file_lines),
        C::dict_opt("lines_from", |r| r.lines_from),
        C::bool("whole_file", |r| r.whole_file),
    ];
    cols.extend(C::provenance(|r| &r.source));
    cols
}

fn subagent_columns() -> Vec<Column<SubagentRow>> {
    type C = Column<SubagentRow>;
    vec![
        C::utf8("session_id", |r| &r.session_id),
        C::utf8("agent_id", |r| &r.agent_id),
        C::utf8_opt("cycle_id", |r| r.cycle_id.as_deref()),
        C::dict("attribution", |r| r.attribution),
        C::utf8_opt("spawn_tool_call_id", |r| r.spawn_tool_call_id.as_deref()),
        C::utf8_opt("parent_agent_id", |r| r.parent_agent_id.as_deref()),
        C::dict_opt("agent_type", |r| r.agent_type.as_deref()),
        C::utf8_opt("workflow", |r| r.workflow.as_deref()),
        C::i32_opt("spawn_depth", |r| r.spawn_depth),
        C::bool_opt("finished", |r| r.finished),
        C::ts_opt("start_ts", |r| r.start_ts),
        C::ts_opt("end_ts", |r| r.end_ts),
        C::i32("n_api_calls", |r| r.n_api_calls),
        C::i32("n_tool_calls", |r| r.n_tool_calls),
        C::i32("n_tool_errors", |r| r.n_tool_errors),
        C::i64("tokens_input", |r| r.tokens_input),
        C::i64("tokens_output", |r| r.tokens_output),
        C::i64("tokens_cache_read", |r| r.tokens_cache_read),
        C::i64("tokens_cache_write", |r| r.tokens_cache_write),
        C::i64("tokens_thinking", |r| r.tokens_thinking),
        C::utf8_opt("description", |r| r.description.as_deref()),
        C::dict("source_path", |r| &r.source_path),
        C::dict_opt("meta_path", |r| r.meta_path.as_deref()),
    ]
}

fn diagnostic_columns() -> Vec<Column<DiagnosticRow>> {
    type C = Column<DiagnosticRow>;
    let mut cols = vec![
        C::utf8("session_id", |r| &r.session_id),
        C::dict("kind", |r| r.kind),
        C::utf8("detail", |r| &r.detail),
        C::i64("count", |r| r.count),
    ];
    cols.extend(C::provenance(|r| &r.first));
    cols.push(C::dict("severity", |r| r.severity));
    cols
}

fn text_columns() -> Vec<Column<TextRow>> {
    type C = Column<TextRow>;
    let mut cols = vec![
        C::utf8("event_uuid", |r| &r.event_uuid),
        C::i32("seq", |r| r.seq),
        C::utf8("session_id", |r| &r.session_id),
        C::utf8_opt("cycle_id", |r| r.cycle_id.as_deref()),
        C::ts("ts", |r| r.ts),
        C::utf8("kind", |r| &r.kind),
        C::utf8("text", |r| &r.text),
    ];
    cols.extend(C::provenance(|r| &r.source));
    cols.extend([
        C::dict_opt("role", |r| r.role.as_deref()),
        C::i32_opt("block", |r| r.block),
        C::bool("is_copy", |r| r.is_copy),
        C::bool("is_inherited", |r| r.is_inherited),
        C::utf8_opt("tool_call_id", |r| r.tool_call_id.as_deref()),
    ]);
    cols
}

fn tool_input_columns() -> Vec<Column<ToolInputRow>> {
    type C = Column<ToolInputRow>;
    let mut cols = vec![
        C::utf8("tool_call_id", |r| &r.tool_call_id),
        C::utf8("session_id", |r| &r.session_id),
        C::utf8_opt("cycle_id", |r| r.cycle_id.as_deref()),
        C::utf8("event_uuid", |r| &r.event_uuid),
        C::ts("ts", |r| r.ts),
        C::utf8_opt("tool_name", |r| r.tool_name.as_deref()),
        C::dict("wire", |r| r.wire),
        C::utf8_opt("wire_name", |r| r.wire_name.as_deref()),
        C::bool("nested", |r| r.nested),
        C::bool("is_inherited", |r| r.is_inherited),
        C::i32_opt("block", |r| r.block),
        C::utf8_opt("command", |r| r.command.as_deref()),
        C::utf8_opt("workdir", |r| r.workdir.as_deref()),
        C::utf8_opt("input", |r| r.input.as_deref()),
        C::utf8_list("paths", |r| &r.paths),
        C::i32_opt("exit_code", |r| r.exit_code),
        C::i64_opt("duration_ms", |r| r.duration_ms),
    ];
    cols.extend(C::provenance(|r| &r.source));
    cols
}

pub fn sessions_batch(rows: &[SessionRow]) -> Result<RecordBatch> {
    batch_of(session_columns(), rows)
}

pub fn cycles_batch(rows: &[CycleRow]) -> Result<RecordBatch> {
    batch_of(cycle_columns(), rows)
}

pub fn api_calls_batch(rows: &[ApiCallRow]) -> Result<RecordBatch> {
    batch_of(api_call_columns(), rows)
}

pub fn tool_calls_batch(rows: &[ToolCallRow]) -> Result<RecordBatch> {
    batch_of(tool_call_columns(), rows)
}

pub fn file_touches_batch(rows: &[FileTouchRow]) -> Result<RecordBatch> {
    batch_of(file_touch_columns(), rows)
}

pub fn file_reads_batch(rows: &[FileReadRow]) -> Result<RecordBatch> {
    batch_of(file_read_columns(), rows)
}

pub fn subagents_batch(rows: &[SubagentRow]) -> Result<RecordBatch> {
    batch_of(subagent_columns(), rows)
}

pub fn diagnostics_batch(rows: &[DiagnosticRow]) -> Result<RecordBatch> {
    batch_of(diagnostic_columns(), rows)
}

pub fn texts_batch(rows: &[TextRow]) -> Result<RecordBatch> {
    batch_of(text_columns(), rows)
}

pub fn tool_inputs_batch(rows: &[ToolInputRow]) -> Result<RecordBatch> {
    batch_of(tool_input_columns(), rows)
}

/// One derived session as record batches, one per table. A table without
/// rows is an empty batch; `texts` and `tool_inputs` are empty unless the
/// session was derived with `include_text`.
#[derive(Debug)]
pub struct SessionBatches {
    pub sessions: RecordBatch,
    pub cycles: RecordBatch,
    pub api_calls: RecordBatch,
    pub tool_calls: RecordBatch,
    pub file_touches: RecordBatch,
    pub subagents: RecordBatch,
    pub diagnostics: RecordBatch,
    pub file_reads: RecordBatch,
    pub texts: RecordBatch,
    pub tool_inputs: RecordBatch,
}

impl SessionBatches {
    /// The tables below `facts/` as `(table name, batch)`, in [`FACT_TABLES`] order.
    pub fn facts(&self) -> [(&'static str, &RecordBatch); 8] {
        [
            ("sessions", &self.sessions),
            ("cycles", &self.cycles),
            ("api_calls", &self.api_calls),
            ("tool_calls", &self.tool_calls),
            ("file_touches", &self.file_touches),
            ("subagents", &self.subagents),
            ("diagnostics", &self.diagnostics),
            ("file_reads", &self.file_reads),
        ]
    }

    /// The content tables as `(table name, batch)`, in [`CONTENT_TABLES`] order.
    pub fn content(&self) -> [(&'static str, &RecordBatch); 2] {
        [("texts", &self.texts), ("tool_inputs", &self.tool_inputs)]
    }
}

/// Build every table's batch for one derived session.
pub fn session_batches(out: &SessionOutput) -> Result<SessionBatches> {
    Ok(SessionBatches {
        sessions: sessions_batch(out.session.as_slice())?,
        cycles: cycles_batch(&out.cycles)?,
        api_calls: api_calls_batch(&out.api_calls)?,
        tool_calls: tool_calls_batch(&out.tool_calls)?,
        file_touches: file_touches_batch(&out.file_touches)?,
        subagents: subagents_batch(&out.subagents)?,
        diagnostics: diagnostics_batch(&out.diagnostics)?,
        file_reads: file_reads_batch(&out.file_reads)?,
        texts: texts_batch(&out.texts)?,
        tool_inputs: tool_inputs_batch(&out.tool_inputs)?,
    })
}
