//! Parquet IO for the CLI dataset: one file per session and table, stamped
//! with the grindstone key/value metadata (spec §3).

use std::fs::File;
use std::path::Path;

use anyhow::{Context, Result};
use grindstone::arrow::record_batch::RecordBatch;
use parquet::arrow::ArrowWriter;
use parquet::basic::Compression;
use parquet::file::metadata::KeyValue;
use parquet::file::properties::WriterProperties;
use parquet::file::reader::{FileReader, SerializedFileReader};

use grindstone::tables::{GENERATOR_VERSION, SCHEMA_VERSION};

/// Write one batch to `path`, stamping the grindstone KV metadata (spec §3).
pub fn write_parquet(path: &Path, batch: &RecordBatch) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let props = WriterProperties::builder()
        .set_compression(Compression::SNAPPY)
        .set_key_value_metadata(Some(vec![
            KeyValue::new(
                "grindstone.schema_version".to_string(),
                SCHEMA_VERSION.to_string(),
            ),
            KeyValue::new(
                "grindstone.generator_version".to_string(),
                GENERATOR_VERSION.to_string(),
            ),
        ]))
        .build();
    let file = File::create(path).with_context(|| format!("creating {}", path.display()))?;
    let mut w = ArrowWriter::try_new(file, batch.schema(), Some(props))?;
    w.write(batch)?;
    w.close()?;
    Ok(())
}

/// Footer-only read: (num_rows, has grindstone KV metadata).
pub fn parquet_footer_info(path: &Path) -> Result<(i64, bool)> {
    let file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let reader = SerializedFileReader::new(file)?;
    let meta = reader.metadata().file_metadata();
    let has_kv = meta
        .key_value_metadata()
        .is_some_and(|kv| kv.iter().any(|k| k.key == "grindstone.schema_version"));
    Ok((meta.num_rows(), has_kv))
}
