//! The CLI's helpers: local-timezone partitioning and `--since` parsing,
//! beside the library's own ([`grindstone::util`], re-exported here).

use anyhow::{anyhow, Result};
use chrono::{Local, TimeZone, Utc};

pub use grindstone::util::*;

/// Local-timezone date (YYYY-MM-DD) for a UTC epoch-ms instant; used for Hive partitioning.
pub fn local_date(ms: i64) -> String {
    Utc.timestamp_millis_opt(ms)
        .single()
        .map(|dt| dt.with_timezone(&Local).format("%Y-%m-%d").to_string())
        .unwrap_or_else(|| "unknown".into())
}

pub fn local_tz_name() -> String {
    iana_time_zone::get_timezone().unwrap_or_else(|_| "unknown".into())
}

/// Parse `--since` values: `30d`, `12h`, `45m`, `90s`, or an absolute
/// `YYYY-MM-DD` / RFC3339 date. Returns a UTC epoch-ms cutoff.
pub fn parse_since(s: &str, now_ms: i64) -> Result<i64> {
    let s = s.trim();
    if let Some(num) = s.strip_suffix(['d', 'h', 'm', 's']) {
        if let Ok(n) = num.parse::<i64>() {
            let unit_ms = match s.as_bytes()[s.len() - 1] {
                b'd' => 86_400_000,
                b'h' => 3_600_000,
                b'm' => 60_000,
                _ => 1_000,
            };
            return Ok(now_ms - n * unit_ms);
        }
    }
    if let Some(ms) = parse_ts_ms(s) {
        return Ok(ms);
    }
    if let Ok(d) = chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        let dt = d.and_hms_opt(0, 0, 0).unwrap();
        return Ok(Utc.from_utc_datetime(&dt).timestamp_millis());
    }
    Err(anyhow!(
        "cannot parse --since value: {s:?} (expected e.g. 30d, 12h, or YYYY-MM-DD)"
    ))
}
