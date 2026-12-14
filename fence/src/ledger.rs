//! What fence records: one JSON line per decision, appended to the ledger.
//!
//! Under kernel-mesh the ledger is the session's sidecar
//! `$KM_HOME/sessions/<id>.x-fence.jsonl`; otherwise `--ledger FILE`, by
//! default `ledger.jsonl` in the run's directory. Every line has `v` (1),
//! `ts` (RFC 3339, UTC) and `kind`:
//!
//! | kind | fields |
//! | --- | --- |
//! | `net` | `host`, `port`, `via` (`connect`, `http` or `loopback`), `decision`: `allow`, `deny`, or `would-deny` in learn mode (let through, but not in `net.allow`); `error` when the connection to an allowed host failed |
//! | `file` | learn mode only: `path`, `op` (`read`, `write`, `exec`), `count`, `decision`: `would-deny` (hidden by an emptied directory, there outside the box) or `hidden` (by `files.hide` or a hidden socket) |
//! | `run` | at the end: `session` (km's session id, under kernel-mesh), `learn`, `exit`, `landlock`, `landlock_abi`, `seccomp`, `allowed`, `denied`, `would_deny` |
//!
//! Lines hold hosts and paths of the machine, never anything the command
//! read or sent.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::Mutex;

use serde_json::{Map, Value, json};

pub fn now_rfc3339() -> String {
    let d = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let secs = d.as_secs() as i64;
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (y, mo, da) = civil_from_days(days);
    format!(
        "{y:04}-{mo:02}-{da:02}T{:02}:{:02}:{:02}.{:03}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60,
        d.subsec_millis()
    )
}

// Howard Hinnant's days-to-civil algorithm.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Counts of the proxy's decisions.
#[derive(Clone, Debug, Default)]
pub struct Stats {
    pub allowed: u64,
    pub denied: u64,
    pub would_deny: u64,
    /// `host:port` → connections refused (or let through in learn mode).
    pub refused: BTreeMap<String, u64>,
}

/// Where decisions go: the ledger, the counts, and one line on stderr the
/// first time a host is refused.
pub struct Sink {
    file: Option<Mutex<File>>,
    stats: Mutex<Stats>,
}

impl Sink {
    pub fn open(path: Option<&Path>) -> std::io::Result<Sink> {
        let file = match path {
            Some(p) => Some(Mutex::new(
                std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .mode(0o600)
                    .custom_flags(libc::O_NOFOLLOW)
                    .open(p)?,
            )),
            None => None,
        };
        Ok(Sink {
            file,
            stats: Mutex::new(Stats::default()),
        })
    }

    /// Appends a line of `kind` with `fields`.
    pub fn write(&self, kind: &str, fields: Map<String, Value>) {
        let Some(file) = &self.file else { return };
        let mut line = Map::new();
        line.insert("v".into(), json!(1));
        line.insert("ts".into(), json!(now_rfc3339()));
        line.insert("kind".into(), json!(kind));
        line.extend(fields);
        let mut text = Value::Object(line).to_string();
        text.push('\n');
        if let Ok(mut f) = file.lock() {
            let _ = f.write_all(text.as_bytes());
        }
    }

    /// Records a decision of the proxy.
    pub fn net(&self, host: &str, port: u16, via: &str, decision: &str, error: Option<&str>) {
        let shown = crate::net::show(host, port);
        let first = {
            let mut s = self.stats.lock().unwrap();
            match decision {
                "allow" => {
                    s.allowed += 1;
                    false
                }
                _ => {
                    if decision == "deny" {
                        s.denied += 1;
                    } else {
                        s.would_deny += 1;
                    }
                    let n = s.refused.entry(shown.clone()).or_default();
                    *n += 1;
                    *n == 1
                }
            }
        };
        if first {
            let safe_shown = shown.escape_debug();
            if decision == "deny" {
                eprintln!(
                    "fence: refused {safe_shown}: {}",
                    error.unwrap_or("not in net.allow")
                );
            } else {
                eprintln!("fence: learn mode let {safe_shown} through; it is not in net.allow");
            }
        }
        let mut m = Map::new();
        m.insert("host".into(), json!(host));
        m.insert("port".into(), json!(port));
        m.insert("via".into(), json!(via));
        m.insert("decision".into(), json!(decision));
        if let Some(e) = error {
            m.insert("error".into(), json!(e));
        }
        self.write("net", m);
    }

    pub fn stats(&self) -> Stats {
        self.stats.lock().unwrap().clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_dates() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(20_769), (2026, 11, 12));
        let t = now_rfc3339();
        assert_eq!(t.len(), 24);
        assert!(t.ends_with('Z'));
    }

    #[test]
    fn lines_and_counts() {
        let t = tempfile::tempdir().unwrap();
        let path = t.path().join("l.jsonl");
        let sink = Sink::open(Some(&path)).unwrap();
        sink.net("api.anthropic.com", 443, "connect", "allow", None);
        sink.net("example.com", 443, "connect", "deny", None);
        sink.net("example.com", 443, "connect", "deny", None);
        let s = sink.stats();
        assert_eq!((s.allowed, s.denied, s.would_deny), (1, 2, 0));
        assert_eq!(s.refused["example.com:443"], 2);
        let text = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[1]["kind"], "net");
        assert_eq!(lines[1]["decision"], "deny");
        assert_eq!(lines[1]["v"], 1);
    }

    #[test]
    fn sink_open_creates_0600_and_refuses_symlinks() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("ledger.jsonl");
        let _sink = Sink::open(Some(&real)).unwrap();
        let mode = std::fs::metadata(&real).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        let target = dir.path().join("victim.txt");
        std::fs::write(&target, "orig").unwrap();
        let link = dir.path().join("symlink.jsonl");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(Sink::open(Some(&link)).is_err());
    }
}
