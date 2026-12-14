//! Lossless local event archive. Each row retains the exact source line bytes,
//! including its newline, and nullable parsed envelope columns for querying.
use arrow::{
    array::{ArrayRef, BinaryArray, StringArray, UInt64Array},
    datatypes::{DataType, Field, Schema},
    record_batch::RecordBatch,
};
use parquet::arrow::ArrowWriter;
use parquet::basic::{Compression, ZstdLevel};
use parquet::file::metadata::KeyValue;
use parquet::file::properties::WriterProperties;
use serde_json::{json, Value};
use std::{collections::HashMap, io::Write, sync::Arc};

/// One caller-bound event source. No filesystem discovery occurs here.
pub struct Input<'a> {
    pub run_id: &'a str,
    pub role: &'a str,
    pub path: &'a str,
    pub bytes: &'a [u8],
}
/// Write a single archive with both arms, without parsing away malformed lines.
/// The caller owns atomic publication, permissions and destination selection.
pub fn write<W: Write + Send>(
    writer: W,
    inputs: &[Input<'_>],
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let names = [
        "run_id",
        "role",
        "source_path",
        "source_sha256",
        "session_id",
        "kind",
        "payload_json",
    ];
    let mut fields: Vec<Field> = names
        .iter()
        .map(|n| Field::new(*n, DataType::Utf8, true))
        .collect();
    fields.extend(
        ["source_line", "byte_start", "byte_end", "seq", "turn"]
            .iter()
            .map(|n| Field::new(*n, DataType::UInt64, true)),
    );
    fields.push(Field::new("raw_line", DataType::Binary, false));
    let schema = Arc::new(Schema::new_with_metadata(
        fields,
        HashMap::from([("grindstone.event_archive".into(), "sdk-events/1".into())]),
    ));
    let mut output = ArrowWriter::try_new(writer, schema.clone(), None)?;
    for input in inputs {
        let hash = format!("sha256:{}", crate::util::sha256_hex(input.bytes));
        let mut offset = 0u64;
        // Bound temporary Arrow buffers independently of the whole input limit.
        let lines: Vec<_> = input.bytes.split_inclusive(|b| *b == b'\n').collect();
        for (chunk, rows) in lines.chunks(1024).enumerate() {
            let mut strings: [Vec<Option<String>>; 7] = Default::default();
            let mut numbers: [Vec<Option<u64>>; 5] = Default::default();
            let mut raw = Vec::new();
            for (i, line) in rows.iter().enumerate() {
                let e: Value = serde_json::from_slice(line).unwrap_or(Value::Null);
                let values = [
                    Some(input.run_id.into()),
                    Some(input.role.into()),
                    Some(input.path.into()),
                    Some(hash.clone()),
                    e["session_id"].as_str().map(str::to_owned),
                    e["kind"].as_str().map(str::to_owned),
                    e.get("payload").map(Value::to_string),
                ];
                for (column, value) in strings.iter_mut().zip(values) {
                    column.push(value);
                }
                for (column, value) in numbers.iter_mut().zip([
                    Some((chunk * 1024 + i + 1) as u64),
                    Some(offset),
                    Some(offset + line.len() as u64),
                    e["seq"].as_u64(),
                    e["turn"].as_u64(),
                ]) {
                    column.push(value);
                }
                offset += line.len() as u64;
                raw.push(*line);
            }
            let mut arrays: Vec<ArrayRef> = strings
                .into_iter()
                .map(|v| Arc::new(StringArray::from(v)) as ArrayRef)
                .collect();
            arrays.extend(
                numbers
                    .into_iter()
                    .map(|v| Arc::new(UInt64Array::from(v)) as ArrayRef),
            );
            arrays.push(Arc::new(BinaryArray::from(raw)));
            output.write(&RecordBatch::try_new(schema.clone(), arrays)?)?;
        }
    }
    output.close()?;
    Ok(())
}

/// Schema version tag written to Parquet key-value metadata for unified audit run archives.
pub const AUDIT_ARCHIVE_FORMAT: &str = "kai-audit-archive/1";

/// One lossless session `events.jsonl` source to pack into a unified audit archive.
pub struct AuditEventSource<'a> {
    pub audit_slug: Option<&'a str>,
    pub phase: Option<&'a str>,
    pub burst_id: Option<&'a str>,
    pub run_id: Option<&'a str>,
    pub arm: Option<&'a str>,
    pub source_path: &'a str,
    pub default_session_id: Option<&'a str>,
    pub bytes: &'a [u8],
}

/// One captured guest `/tmp` scratchpad file to pack into a unified audit archive.
pub struct ScratchpadFileSource<'a> {
    pub audit_slug: Option<&'a str>,
    pub phase: Option<&'a str>,
    pub burst_id: Option<&'a str>,
    pub run_id: Option<&'a str>,
    pub arm: Option<&'a str>,
    pub source_path: &'a str,
    pub rel_path: &'a str,
    pub guest_path: &'a str,
    pub session_id: Option<&'a str>,
    pub executable: bool,
    pub rev: Option<u32>,
    pub first_turn: Option<u64>,
    pub last_turn: Option<u64>,
    pub last_seq: Option<u64>,
    pub mtime_ms: Option<u64>,
    pub bytes: &'a [u8],
}

/// One skipped guest `/tmp` entry notice to pack into a unified audit archive.
pub struct ScratchpadSkippedSource<'a> {
    pub audit_slug: Option<&'a str>,
    pub phase: Option<&'a str>,
    pub burst_id: Option<&'a str>,
    pub run_id: Option<&'a str>,
    pub arm: Option<&'a str>,
    pub source_path: &'a str,
    pub rel_path: &'a str,
    pub guest_path: &'a str,
    pub session_id: Option<&'a str>,
    pub size_bytes: u64,
    pub reason: &'a str,
}

/// Row counters returned by [`write_audit_archive`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AuditArchiveStats {
    pub total_rows: u64,
    pub event_rows: u64,
    pub scratchpad_file_rows: u64,
    pub scratchpad_skipped_rows: u64,
}

fn audit_archive_schema() -> Arc<Schema> {
    let mut fields: Vec<Field> = vec![Field::new("record_type", DataType::Utf8, false)];
    let nullable_utf8 = [
        "audit_slug",
        "phase",
        "burst_id",
        "run_id",
        "arm",
        "role",
        "source_path",
        "guest_path",
        "source_sha256",
        "session_id",
        "kind",
        "payload_json",
        "text_content",
    ];
    fields.extend(
        nullable_utf8
            .iter()
            .map(|n| Field::new(*n, DataType::Utf8, true)),
    );
    let nullable_u64 = [
        "source_line",
        "byte_start",
        "byte_end",
        "size_bytes",
        "seq",
        "turn",
        "ts_ms",
    ];
    fields.extend(
        nullable_u64
            .iter()
            .map(|n| Field::new(*n, DataType::UInt64, true)),
    );
    fields.push(Field::new("raw_bytes", DataType::Binary, false));
    Arc::new(Schema::new_with_metadata(
        fields,
        HashMap::from([
            (
                "grindstone.event_archive".into(),
                AUDIT_ARCHIVE_FORMAT.into(),
            ),
            (
                "grindstone.schema_version".into(),
                crate::tables::SCHEMA_VERSION.into(),
            ),
            (
                "grindstone.generator_version".into(),
                crate::tables::GENERATOR_VERSION.into(),
            ),
        ]),
    ))
}

struct AuditRowBuilder {
    record_type: Vec<&'static str>,
    strings: [Vec<Option<String>>; 13],
    numbers: [Vec<Option<u64>>; 7],
    raw: Vec<Vec<u8>>,
}

impl AuditRowBuilder {
    fn new() -> Self {
        Self {
            record_type: Vec::new(),
            strings: Default::default(),
            numbers: Default::default(),
            raw: Vec::new(),
        }
    }

    fn len(&self) -> usize {
        self.record_type.len()
    }

    fn push(
        &mut self,
        record_type: &'static str,
        strings: [Option<String>; 13],
        numbers: [Option<u64>; 7],
        raw: Vec<u8>,
    ) {
        self.record_type.push(record_type);
        for (col, val) in self.strings.iter_mut().zip(strings) {
            col.push(val);
        }
        for (col, val) in self.numbers.iter_mut().zip(numbers) {
            col.push(val);
        }
        self.raw.push(raw);
    }

    fn flush<W: Write + Send>(
        &mut self,
        schema: &Arc<Schema>,
        output: &mut ArrowWriter<W>,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        if self.record_type.is_empty() {
            return Ok(());
        }
        let mut arrays: Vec<ArrayRef> = Vec::with_capacity(22);
        arrays.push(Arc::new(StringArray::from(std::mem::take(
            &mut self.record_type,
        ))));
        for col in &mut self.strings {
            arrays.push(Arc::new(StringArray::from(std::mem::take(col))));
        }
        for col in &mut self.numbers {
            arrays.push(Arc::new(UInt64Array::from(std::mem::take(col))));
        }
        let raw_owned = std::mem::take(&mut self.raw);
        let raw_refs: Vec<&[u8]> = raw_owned.iter().map(Vec::as_slice).collect();
        arrays.push(Arc::new(BinaryArray::from(raw_refs)));
        output.write(&RecordBatch::try_new(schema.clone(), arrays)?)?;
        Ok(())
    }
}

/// Write a single Zstd-compressed Parquet archive (`kai-audit-archive/1`) combining
/// lossless session event logs and captured guest `/tmp` scratchpad files.
pub fn write_audit_archive<W: Write + Send>(
    writer: W,
    events: &[AuditEventSource<'_>],
    scratchpad_files: &[ScratchpadFileSource<'_>],
    scratchpad_skipped: &[ScratchpadSkippedSource<'_>],
) -> Result<AuditArchiveStats, Box<dyn std::error::Error + Send + Sync>> {
    let schema = audit_archive_schema();
    let props = WriterProperties::builder()
        .set_compression(Compression::ZSTD(ZstdLevel::default()))
        .set_key_value_metadata(Some(vec![
            KeyValue::new(
                "grindstone.event_archive".to_string(),
                AUDIT_ARCHIVE_FORMAT.to_string(),
            ),
            KeyValue::new(
                "grindstone.schema_version".to_string(),
                crate::tables::SCHEMA_VERSION.to_string(),
            ),
            KeyValue::new(
                "grindstone.generator_version".to_string(),
                crate::tables::GENERATOR_VERSION.to_string(),
            ),
        ]))
        .build();
    let mut output = ArrowWriter::try_new(writer, schema.clone(), Some(props))?;
    let mut batch = AuditRowBuilder::new();
    let mut stats = AuditArchiveStats::default();

    for src in events {
        let hash = format!("sha256:{}", crate::util::sha256_hex(src.bytes));
        let mut offset: u64 = 0;
        let mut line_no: u64 = 0;
        for line in src.bytes.split_inclusive(|b| *b == b'\n') {
            line_no = line_no.saturating_add(1);
            let line_len = line.len() as u64;
            let byte_start = offset;
            let byte_end = offset.saturating_add(line_len);
            offset = byte_end;

            let e: Value = serde_json::from_slice(line).unwrap_or(Value::Null);
            let sid = e["session_id"]
                .as_str()
                .map(str::to_owned)
                .or_else(|| src.default_session_id.map(str::to_owned));
            let kind = e["kind"].as_str().map(str::to_owned);
            let payload_json = e.get("payload").map(Value::to_string);
            let seq = e["seq"].as_u64();
            let turn = e["turn"].as_u64();
            let ts_ms = e["ts_ms"].as_u64();

            batch.push(
                "session_event",
                [
                    src.audit_slug.map(str::to_owned),
                    src.phase.map(str::to_owned),
                    src.burst_id.map(str::to_owned),
                    src.run_id.map(str::to_owned),
                    src.arm.map(str::to_owned),
                    Some("session_log".into()),
                    Some(src.source_path.into()),
                    None,
                    Some(hash.clone()),
                    sid,
                    kind,
                    payload_json,
                    None,
                ],
                [
                    Some(line_no),
                    Some(byte_start),
                    Some(byte_end),
                    Some(line_len),
                    seq,
                    turn,
                    ts_ms,
                ],
                line.to_vec(),
            );
            stats.event_rows = stats.event_rows.saturating_add(1);
            stats.total_rows = stats.total_rows.saturating_add(1);
            if batch.len() >= 1024 {
                batch.flush(&schema, &mut output)?;
            }
        }
    }

    for sp in scratchpad_files {
        let hash = format!("sha256:{}", crate::util::sha256_hex(sp.bytes));
        let size_bytes = sp.bytes.len() as u64;
        let text_content = std::str::from_utf8(sp.bytes).ok().map(str::to_owned);
        let meta = json!({
            "rel_path": sp.rel_path,
            "guest_path": sp.guest_path,
            "size_bytes": size_bytes,
            "executable": sp.executable,
            "rev": sp.rev,
            "first_turn": sp.first_turn,
            "last_turn": sp.last_turn,
            "last_seq": sp.last_seq,
            "mtime_ms": sp.mtime_ms,
        })
        .to_string();
        batch.push(
            "scratchpad_file",
            [
                sp.audit_slug.map(str::to_owned),
                sp.phase.map(str::to_owned),
                sp.burst_id.map(str::to_owned),
                sp.run_id.map(str::to_owned),
                sp.arm.map(str::to_owned),
                Some("scratchpad".into()),
                Some(sp.source_path.into()),
                Some(sp.guest_path.into()),
                Some(hash),
                sp.session_id.map(str::to_owned),
                Some("scratchpad_file".into()),
                Some(meta),
                text_content,
            ],
            [
                None,
                Some(0),
                Some(size_bytes),
                Some(size_bytes),
                sp.last_seq,
                sp.last_turn,
                sp.mtime_ms,
            ],
            sp.bytes.to_vec(),
        );
        stats.scratchpad_file_rows = stats.scratchpad_file_rows.saturating_add(1);
        stats.total_rows = stats.total_rows.saturating_add(1);
        if batch.len() >= 1024 {
            batch.flush(&schema, &mut output)?;
        }
    }

    for sk in scratchpad_skipped {
        let meta = json!({
            "rel_path": sk.rel_path,
            "guest_path": sk.guest_path,
            "size_bytes": sk.size_bytes,
            "reason": sk.reason,
        })
        .to_string();
        batch.push(
            "scratchpad_skipped",
            [
                sk.audit_slug.map(str::to_owned),
                sk.phase.map(str::to_owned),
                sk.burst_id.map(str::to_owned),
                sk.run_id.map(str::to_owned),
                sk.arm.map(str::to_owned),
                Some("scratchpad".into()),
                Some(sk.source_path.into()),
                Some(sk.guest_path.into()),
                None,
                sk.session_id.map(str::to_owned),
                Some("scratchpad_skipped".into()),
                Some(meta),
                None,
            ],
            [None, None, None, Some(sk.size_bytes), None, None, None],
            Vec::new(),
        );
        stats.scratchpad_skipped_rows = stats.scratchpad_skipped_rows.saturating_add(1);
        stats.total_rows = stats.total_rows.saturating_add(1);
        if batch.len() >= 1024 {
            batch.flush(&schema, &mut output)?;
        }
    }

    batch.flush(&schema, &mut output)?;
    output.close()?;
    Ok(stats)
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow::array::Array;
    use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
    #[test]
    fn archive_roundtrips_malformed_and_non_utf8_bytes_and_both_arms() {
        let a = b"{\"seq\":1,\"kind\":\"ready\"}\nnot-json\n\xff";
        let b = b"{\"seq\":2,\"payload\":{}}\n";
        let mut bytes = vec![];
        write(
            &mut bytes,
            &[
                Input {
                    run_id: "run",
                    role: "without",
                    path: "a",
                    bytes: a,
                },
                Input {
                    run_id: "run",
                    role: "with",
                    path: "b",
                    bytes: b,
                },
            ],
        )
        .unwrap();
        // Parquet's reader accepts a file; use an anonymous temporary file in
        // the package integration test instead of coupling the library to fs.
        assert_eq!(&bytes[..4], b"PAR1");
        let path = std::env::temp_dir().join(format!(
            "grindstone-event-archive-{}.parquet",
            std::process::id()
        ));
        std::fs::write(&path, bytes).unwrap();
        let reader = ParquetRecordBatchReaderBuilder::try_new(std::fs::File::open(&path).unwrap())
            .unwrap()
            .build()
            .unwrap();
        let mut restored = vec![];
        let mut roles = vec![];
        for batch in reader {
            let batch = batch.unwrap();
            let raw = batch
                .column_by_name("raw_line")
                .unwrap()
                .as_any()
                .downcast_ref::<BinaryArray>()
                .unwrap();
            let role = batch
                .column_by_name("role")
                .unwrap()
                .as_any()
                .downcast_ref::<StringArray>()
                .unwrap();
            for i in 0..raw.len() {
                restored.extend_from_slice(raw.value(i));
                roles.push(role.value(i).to_owned());
            }
        }
        std::fs::remove_file(path).unwrap();
        assert_eq!(restored, [a.as_slice(), b.as_slice()].concat());
        assert_eq!(roles, ["without", "without", "without", "with"]);
    }
    #[test]
    #[ignore = "requires caller-supplied local result archive"]
    fn verify_local_archive_against_sources() {
        use std::collections::BTreeMap;
        let root = std::path::PathBuf::from(
            std::env::var_os("GRINDSTONE_ARCHIVE_RESULT").expect("result root"),
        );
        let file = std::fs::File::open(root.join("session-logs.parquet")).unwrap();
        let builder = ParquetRecordBatchReaderBuilder::try_new(file).unwrap();
        assert_eq!(
            builder.schema().metadata()["grindstone.event_archive"],
            "sdk-events/1"
        );
        let mut restored: BTreeMap<String, Vec<u8>> = BTreeMap::new();
        for batch in builder.build().unwrap() {
            let batch = batch.unwrap();
            let string = |key| {
                batch
                    .column_by_name(key)
                    .unwrap()
                    .as_any()
                    .downcast_ref::<StringArray>()
                    .unwrap()
            };
            let raw = batch
                .column_by_name("raw_line")
                .unwrap()
                .as_any()
                .downcast_ref::<BinaryArray>()
                .unwrap();
            let start = batch
                .column_by_name("byte_start")
                .unwrap()
                .as_any()
                .downcast_ref::<UInt64Array>()
                .unwrap();
            let end = batch
                .column_by_name("byte_end")
                .unwrap()
                .as_any()
                .downcast_ref::<UInt64Array>()
                .unwrap();
            for i in 0..batch.num_rows() {
                let path = string("source_path").value(i);
                assert!(std::path::Path::new(path)
                    .components()
                    .all(|c| matches!(c, std::path::Component::Normal(_))));
                let bytes = restored.entry(path.into()).or_default();
                assert_eq!(start.value(i), bytes.len() as u64);
                bytes.extend_from_slice(raw.value(i));
                assert_eq!(end.value(i), bytes.len() as u64);
                let source = std::fs::read(root.join(path)).unwrap();
                assert_eq!(
                    string("source_sha256").value(i),
                    format!("sha256:{}", crate::util::sha256_hex(&source))
                );
            }
        }
        assert_eq!(restored.len(), 2);
        for (path, bytes) in restored {
            assert_eq!(bytes, std::fs::read(root.join(path)).unwrap());
        }
    }
}
