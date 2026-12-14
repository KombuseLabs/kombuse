//! Descriptive metrics for untimed SDK traces. Capture coverage, parser coverage
//! and metric item coverage are independent. No primary run totals are changed.
use crate::measure::Measure;
use grindstone::adapters::sdk_stream::{Coverage, Source, Trace};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Metric {
    pub value: Option<f64>,
    pub n: u64,
    pub of: u64,
}
impl From<Measure> for Metric {
    fn from(m: Measure) -> Self {
        Self {
            value: m.value(),
            n: m.n,
            of: m.of,
        }
    }
}
/// Only catalogued numbers and coverage; safe to project without local ids.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Summary {
    pub catalog: String,
    pub coverage: Coverage,
    pub metrics: BTreeMap<String, Metric>,
}
/// Local provenance is separate from the portable summary.
#[derive(Clone, Debug, Serialize)]
pub struct Evidence {
    pub summary: Summary,
    pub contributors: BTreeMap<String, Vec<Source>>,
}
/// Retain count evidence even when a trace has no timestamps or native session
/// row. Unsupported capture with no facts has an unknown count, never zero.
pub fn summarize(trace: &Trace) -> Evidence {
    let mut metrics = BTreeMap::new();
    let mut contributors = BTreeMap::new();
    let count = |n: usize| {
        if n == 0 && trace.coverage.state != "complete" {
            Measure::sum([None])
        } else {
            Measure::exact(n as f64, n as u64)
        }
    };
    metrics.insert("tool_calls".into(), count(trace.tools.len()).into());
    contributors.insert(
        "tool_calls".into(),
        trace.tools.iter().map(|t| t.source.clone()).collect(),
    );
    metrics.insert(
        "tool_errors".into(),
        if trace.tools.is_empty() && trace.coverage.state != "complete" {
            Measure::sum([None])
        } else {
            Measure::sum(
                trace
                    .tools
                    .iter()
                    .map(|t| t.error.map(|e| if e { 1.0 } else { 0.0 })),
            )
        }
        .into(),
    );
    contributors.insert(
        "tool_errors".into(),
        trace
            .tools
            .iter()
            .filter_map(|t| t.result_source.clone())
            .collect(),
    );
    metrics.insert("api_calls".into(), count(trace.requests.len()).into());
    contributors.insert(
        "api_calls".into(),
        trace
            .requests
            .iter()
            .flat_map(|r| r.sources.clone())
            .collect(),
    );
    let reads: Vec<_> = trace
        .tools
        .iter()
        .filter(|t| t.name == "Read" && t.input["file_path"].is_string())
        .collect();
    metrics.insert("file_reads".into(), count(reads.len()).into());
    contributors.insert(
        "file_reads".into(),
        reads.iter().map(|t| t.source.clone()).collect(),
    );
    for key in [
        "input_tokens",
        "output_tokens",
        "cache_read_input_tokens",
        "cache_creation_input_tokens",
    ] {
        let measure = if trace.requests.is_empty() && trace.coverage.state != "complete" {
            Measure::sum([None])
        } else {
            Measure::sum(
                trace
                    .requests
                    .iter()
                    .map(|r| r.usage.get(key).copied().flatten().map(|n| n as f64)),
            )
        };
        metrics.insert(key.into(), measure.into());
        contributors.insert(
            key.into(),
            trace
                .requests
                .iter()
                .filter(|r| r.usage.get(key).copied().flatten().is_some())
                .flat_map(|r| r.sources.clone())
                .collect(),
        );
    }
    // The envelope has no clock. A zero duration would fabricate a measurement.
    metrics.insert("tool_duration_ms".into(), Measure::sum([None]).into());
    contributors.insert("tool_duration_ms".into(), vec![]);
    Evidence {
        summary: Summary {
            catalog: "sdk-trace/1".into(),
            coverage: trace.coverage.clone(),
            metrics,
        },
        contributors,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn missing_capture_is_not_zero_and_never_produces_timing() {
        let t = grindstone::adapters::sdk_stream::derive(b"", None);
        let e = summarize(&t);
        assert_eq!(e.summary.metrics["tool_calls"].value, None);
        assert_eq!(e.summary.metrics["tool_duration_ms"].value, None);
    }
}
