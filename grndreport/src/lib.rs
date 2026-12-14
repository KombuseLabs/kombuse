//! grndreport: read grindstone datasets (Parquet facts + manifest) with
//! DuckDB and render a usage report for a person or an agent, check the files
//! against grindstone's schema contract (`schema`), or compare derived values
//! with another analytics unit by unit (`compare`).
//!
//! One deterministic operation: `load` -> `analyze` -> `Report`, then any of
//! the renderers in `render`. The `Report` struct serialized as JSON is the
//! machine contract (`REPORT_VERSION`).
//!
//! Reading Parquet datasets (`read`), `schema` and `compare` need DuckDB,
//! the default feature `duckdb`. Without it the analysis still runs on rows
//! a caller hands in, e.g. sessions grindstone derived in memory
//! (`derived::dataset`).
//!
//! `sessions` is the second preset: one row per session with every metric of
//! the catalog in `metrics`, each value a `measure::Measure` that carries
//! how many of the items it should cover it holds (`SESSIONS_VERSION`,
//! `METRICS_VERSION`).

pub mod analyze;
pub mod cohorts;
#[cfg(feature = "duckdb")]
pub mod compare;
pub mod derived;
pub mod exec_classify;
pub mod friction;
pub mod labels;
pub mod measure;
pub mod metrics;
pub mod model;
pub mod pricing;
#[cfg(feature = "duckdb")]
pub mod read;
pub mod reads;
pub mod render;
#[cfg(feature = "duckdb")]
pub mod schema;
pub mod sessions;
pub mod tools;
#[cfg(feature = "fs")]
pub mod trial;
pub mod util;

pub use analyze::{analyze, Options, Report, REPORT_VERSION};
pub use measure::Measure;
pub use model::{Dataset, Manifest};
pub use pricing::Pricing;
#[cfg(feature = "duckdb")]
pub use read::{load, load_all, load_manifest, merge_manifests, Filter};

/// Output formats a report can be rendered in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Text,
    Markdown,
    Html,
    Json,
}

impl Format {
    pub fn render(self, r: &Report) -> String {
        match self {
            Format::Text => render::text::render(r),
            Format::Markdown => render::markdown::render(r),
            Format::Html => render::html::render(r),
            Format::Json => serde_json::to_string_pretty(r).expect("report serializes") + "\n",
        }
    }
}

pub mod trace;
