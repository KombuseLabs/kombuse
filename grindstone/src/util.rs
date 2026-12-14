//! Small helpers: hashing and UTC timestamp handling. Local-timezone
//! partitioning and `--since` parsing belong to the CLI (`grindstone-cli`).

use chrono::{DateTime, TimeZone, Utc};
use serde_json::Value;
use sha2::{Digest, Sha256};

pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    let d = h.finalize();
    let mut s = String::with_capacity(64);
    for b in d {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

/// A working directory as a path. Codex command items (Codex 0.158–0.166)
/// write their `cwd` as a `file://` URI, percent-encoded; every other
/// working directory the transcripts name is a path. A URI is decoded to
/// its path; one naming a host other than `localhost`, or whose decoded
/// bytes are no UTF-8, is kept as written, as is anything else.
pub fn file_uri_path(dir: &str) -> String {
    let Some(rest) = dir.strip_prefix("file://") else {
        return dir.to_string();
    };
    let path = rest.strip_prefix("localhost").unwrap_or(rest);
    if !path.starts_with('/') {
        return dir.to_string();
    }
    let hex = |b: Option<&u8>| b.and_then(|b| (*b as char).to_digit(16));
    let bytes = path.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if let (Some(hi), Some(lo)) = (hex(bytes.get(i + 1)), hex(bytes.get(i + 2))) {
                out.push((hi * 16 + lo) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| dir.to_string())
}

/// A JSON value in the form `tool_calls.input_sha256` hashes: compact, object
/// keys sorted by their UTF-8 bytes at every depth, strings and numbers as
/// serde_json writes them (non-ASCII stays UTF-8, no `\u` escapes). The keys
/// are sorted here rather than by the map, so a consumer that turns on
/// serde_json's `preserve_order` gets the same form. With `arbitrary_precision`
/// numbers keep the digits the transcript wrote, which can change the form of
/// non-integers and exponents.
pub fn canonical_json(v: &Value) -> String {
    let mut out = String::new();
    write_canonical(v, &mut out);
    out
}

fn write_canonical(v: &Value, out: &mut String) {
    match v {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort_unstable();
            out.push('{');
            for (i, k) in keys.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::to_string(k).unwrap_or_default());
                out.push(':');
                write_canonical(&map[k], out);
            }
            out.push('}');
        }
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_canonical(item, out);
            }
            out.push(']');
        }
        scalar => out.push_str(&serde_json::to_string(scalar).unwrap_or_default()),
    }
}

/// Parse an ISO-8601 timestamp to epoch milliseconds (UTC).
pub fn parse_ts_ms(ts: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(ts)
        .ok()
        .map(|dt| dt.with_timezone(&Utc).timestamp_millis())
}

pub fn ms_to_rfc3339(ms: i64) -> String {
    Utc.timestamp_millis_opt(ms)
        .single()
        .map(|dt| dt.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
        .unwrap_or_else(|| ms.to_string())
}

#[cfg(test)]
mod tests {
    use super::{canonical_json, file_uri_path};
    use serde_json::json;

    #[test]
    fn file_uris_become_paths() {
        assert_eq!(file_uri_path("file:///home/dev/x"), "/home/dev/x");
        assert_eq!(
            file_uri_path("file:///home/s%C3%BCb%20dir"),
            "/home/süb dir"
        );
        assert_eq!(file_uri_path("file://localhost/tmp"), "/tmp");
        // paths, other hosts, broken escapes and non-UTF-8 stay as written
        assert_eq!(file_uri_path("/home/dev/x"), "/home/dev/x");
        assert_eq!(file_uri_path("file://server/share"), "file://server/share");
        assert_eq!(file_uri_path("file:///a%2"), "/a%2");
        assert_eq!(file_uri_path("file:///a%zz"), "/a%zz");
        assert_eq!(file_uri_path("file:///a%FF"), "file:///a%FF");
    }

    #[test]
    fn canonical_json_sorts_keys_at_every_depth() {
        let a = json!({"b": 1, "a": {"y": [true, null], "x": "ü"}});
        let b: serde_json::Value =
            serde_json::from_str(r#"{"a":{"x":"ü","y":[true,null]},"b":1}"#).unwrap();
        assert_eq!(
            canonical_json(&a),
            r#"{"a":{"x":"ü","y":[true,null]},"b":1}"#
        );
        assert_eq!(canonical_json(&a), canonical_json(&b));
    }

    #[test]
    fn canonical_json_keeps_serde_json_escapes_and_numbers() {
        // byte order: uppercase before lowercase, "a" before "ab"
        let v = json!({"ab": "q\"\n\u{1}", "a": 1.5, "B": -0, "é": 10});
        assert_eq!(
            canonical_json(&v),
            "{\"B\":0,\"a\":1.5,\"ab\":\"q\\\"\\n\\u0001\",\"é\":10}"
        );
        assert_eq!(canonical_json(&json!({})), "{}");
        assert_eq!(canonical_json(&json!("plain")), "\"plain\"");
    }
}
