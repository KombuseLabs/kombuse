//! Learn mode (`fence run --learn`) and `fence propose`.
//!
//! A learn run keeps the box closed and records what the command reached
//! for beyond it, so that a policy can be written for a kind of task:
//!
//! - **Network.** The proxy lets every host through and records those
//!   outside `net.allow` as `would-deny`.
//! - **Files.** fence runs bubblewrap under `strace -f` from outside the
//!   box (so the box's own syscall filter stays on) and keeps the file
//!   syscalls that come after the stage's mark ([`MARK`]), i.e. the
//!   command's own. Absolute paths below an emptied directory that exist
//!   on the machine are recorded as `would-deny`; paths the policy hides on
//!   purpose (`files.hide`, sockets) as `hidden`. Relative paths are not
//!   resolved and are left out. The trace runs as the user, without
//!   privileges; it needs `strace` on `PATH`.
//!
//! The proposal is a policy fragment: the hosts, and the paths, each as it
//! was accessed, or the directory two levels below the emptied one when
//! more than eight paths share it. Paths that usually hold credentials
//! (`~/.ssh`, `~/.claude`, `~/.config/gh`, …) are written commented out,
//! with the reason. It is a draft to read, never applied by itself.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};

use crate::policy::{Resolved, display, normalize};

/// The path the stage in the box touches right before the command starts.
pub const MARK: &str = "/.fence-learn-start";

/// Paths below the home directory that usually hold credentials or the
/// user's own agent configuration.
pub const SENSITIVE: &[&str] = &[
    ".ssh",
    ".gnupg",
    ".aws",
    ".azure",
    ".kube",
    ".docker",
    ".netrc",
    ".git-credentials",
    ".npmrc",
    ".pypirc",
    ".vault-token",
    ".password-store",
    ".local/share/keyrings",
    ".config/gh",
    ".config/gcloud",
    ".config/hub",
    ".cargo/credentials",
    ".cargo/credentials.toml",
    ".claude",
    ".claude.json",
    ".codex",
    ".km",
];

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Op {
    Read,
    Write,
    Exec,
}

impl Op {
    pub fn as_str(&self) -> &'static str {
        match self {
            Op::Read => "read",
            Op::Write => "write",
            Op::Exec => "exec",
        }
    }
}

/// One syscall line of the trace: its name, its absolute paths, its kind.
#[derive(Debug, PartialEq)]
pub struct Call {
    pub name: String,
    pub paths: Vec<PathBuf>,
    pub op: Op,
}

const WRITING: &[&str] = &[
    "mkdir",
    "mkdirat",
    "unlink",
    "unlinkat",
    "rmdir",
    "rename",
    "renameat",
    "renameat2",
    "creat",
    "truncate",
    "symlink",
    "symlinkat",
    "link",
    "linkat",
    "chmod",
    "fchmodat",
    "fchmodat2",
    "chown",
    "lchown",
    "fchownat",
    "utimensat",
    "mknod",
    "mknodat",
    "setxattr",
    "lsetxattr",
    "removexattr",
    "lremovexattr",
];

/// The calls after the mark; none when the mark is missing (the command
/// never started).
pub fn calls(trace: &str) -> Vec<Call> {
    let mut out = Vec::new();
    let mut started = false;
    for line in trace.lines() {
        if !started {
            started = line.contains(&format!("\"{MARK}\""));
            continue;
        }
        if let Some(c) = parse_line(line) {
            out.push(c);
        }
    }
    out
}

/// `PID  name(args) = result`, as `strace -f -o FILE` writes it.
pub fn parse_line(line: &str) -> Option<Call> {
    let rest = line
        .trim_start_matches(|c: char| c.is_ascii_digit())
        .trim_start();
    let rest = rest.strip_prefix("<... ").unwrap_or(rest);
    let end = rest.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))?;
    let name = &rest[..end];
    if name.is_empty() {
        return None;
    }
    let paths: Vec<PathBuf> = strings(&rest[end..])
        .into_iter()
        .filter(|s| s.first() == Some(&b'/'))
        .map(|s| normalize(Path::new(&OsString::from_vec(s))))
        .collect();
    if paths.is_empty() {
        return None;
    }
    let op = if name.starts_with("exec") {
        Op::Exec
    } else if WRITING.contains(&name)
        || has_flag(line, b"O_WRONLY")
        || has_flag(line, b"O_RDWR")
        || has_flag(line, b"O_CREAT")
    {
        Op::Write
    } else {
        Op::Read
    };
    Some(Call {
        name: name.to_string(),
        paths,
        op,
    })
}

/// Whether an `open` flag token appears outside double-quoted strings in a
/// strace line (a filename containing `O_WRONLY` is not an open flag).
fn has_flag(line: &str, flag: &[u8]) -> bool {
    let b = line.as_bytes();
    let mut i = 0;
    let mut quoted = false;
    while i < b.len() {
        if b[i] == b'\\' && quoted {
            i += 2;
            continue;
        }
        if b[i] == b'"' {
            quoted = !quoted;
        } else if !quoted && b[i..].starts_with(flag) {
            return true;
        }
        i += 1;
    }
    false
}

/// The double-quoted strings of a line, with strace's escapes undone.
fn strings(s: &str) -> Vec<Vec<u8>> {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i] != b'"' {
            i += 1;
            continue;
        }
        i += 1;
        let mut cur = Vec::new();
        while i < b.len() && b[i] != b'"' {
            if b[i] == b'\\' && i + 1 < b.len() {
                i += 1;
                match b[i] {
                    b'n' => cur.push(b'\n'),
                    b't' => cur.push(b'\t'),
                    b'r' => cur.push(b'\r'),
                    b'v' => cur.push(0x0b),
                    b'f' => cur.push(0x0c),
                    b'x' => {
                        let hex = s.get(i + 1..i + 3).unwrap_or("");
                        if let Ok(v) = u8::from_str_radix(hex, 16) {
                            cur.push(v);
                            i += 2;
                        }
                    }
                    d @ b'0'..=b'7' => {
                        let mut v = (d - b'0') as u32;
                        let mut k = 0;
                        while k < 2 && i + 1 < b.len() && (b'0'..=b'7').contains(&b[i + 1]) {
                            i += 1;
                            v = v * 8 + (b[i] - b'0') as u32;
                            k += 1;
                        }
                        cur.push(v as u8);
                    }
                    other => cur.push(other),
                }
            } else {
                cur.push(b[i]);
            }
            i += 1;
        }
        out.push(cur);
        i += 1;
    }
    out
}

/// What the command reached for beyond the box.
#[derive(Clone, Debug, PartialEq)]
pub struct Hit {
    pub path: PathBuf,
    pub op: Op,
    pub count: u64,
    /// `would-deny` or `hidden`.
    pub decision: &'static str,
}

/// The accesses of a trace to paths the box keeps out, among those that
/// exist on the machine (`exists`).
pub fn hits(
    trace: &str,
    r: &Resolved,
    sockets: &[PathBuf],
    exists: impl Fn(&Path) -> bool,
) -> Vec<Hit> {
    let mut seen: BTreeMap<(PathBuf, Op), (u64, &'static str)> = BTreeMap::new();
    for call in calls(trace) {
        for p in call.paths {
            if p == Path::new(MARK) {
                continue;
            }
            let decision = if r.hide.iter().chain(sockets).any(|h| p.starts_with(h)) {
                "hidden"
            } else if !r.visible(&p) && r.empty.iter().any(|e| p.starts_with(e)) {
                "would-deny"
            } else {
                continue;
            };
            if !exists(&p) {
                continue;
            }
            let e = seen.entry((p, call.op.clone())).or_insert((0, decision));
            e.0 += 1;
        }
    }
    seen.into_iter()
        .map(|((path, op), (count, decision))| Hit {
            path,
            op,
            count,
            decision,
        })
        .collect()
}

/// Whether a path is, or holds, one of [`SENSITIVE`].
pub fn sensitive(path: &Path, home: &Path) -> Option<&'static str> {
    let rel = path.strip_prefix(home).ok()?;
    SENSITIVE.iter().copied().find(|s| {
        let s = Path::new(s);
        rel.starts_with(s) || (s.starts_with(rel) && !rel.as_os_str().is_empty())
    })
}

/// The paths to propose: each one, or the directory two levels below its
/// emptied directory where more than eight share it.
pub fn collapse(paths: &[(PathBuf, u64)], roots: &[PathBuf]) -> Vec<(PathBuf, u64)> {
    let key = |p: &Path| -> Option<PathBuf> {
        let root = roots
            .iter()
            .filter(|r| p.starts_with(r))
            .max_by_key(|r| r.as_os_str().len())?;
        let rel = p.strip_prefix(root).ok()?;
        let mut c = rel.components();
        let (a, b) = (c.next()?, c.next()?);
        c.next()?;
        Some(root.join(a).join(b))
    };
    let mut groups: BTreeMap<PathBuf, Vec<(PathBuf, u64)>> = BTreeMap::new();
    let mut single: Vec<(PathBuf, u64)> = Vec::new();
    for (p, n) in paths {
        match key(p) {
            Some(k) => groups.entry(k).or_default().push((p.clone(), *n)),
            None => single.push((p.clone(), *n)),
        }
    }
    let mut out = single;
    for (k, members) in groups {
        if members.len() > 8 {
            out.push((
                k,
                members
                    .iter()
                    .map(|(_, n)| *n)
                    .fold(0u64, u64::saturating_add),
            ));
        } else {
            out.extend(members);
        }
    }
    out.sort();
    // A path below one already proposed adds nothing.
    let mut kept: Vec<(PathBuf, u64)> = Vec::new();
    for (p, n) in out {
        if let Some(parent) = kept.iter_mut().find(|(k, _)| p.starts_with(k)) {
            parent.1 = parent.1.saturating_add(n);
        } else {
            kept.push((p, n));
        }
    }
    kept
}

fn toml_str(s: &str) -> String {
    toml::Value::String(s.to_string()).to_string()
}

fn one_line(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

/// The policy fragment for `hosts` and `paths` (with their counts).
pub fn proposal(
    hosts: &BTreeMap<String, u64>,
    paths: &[(PathBuf, u64)],
    roots: &[PathBuf],
    home: &Path,
    runs: usize,
) -> String {
    let mut s = format!(
        "# fence propose: what {runs} learn run(s) reached for beyond the box.\n\
         # A draft to read: add what the task needs to a policy file.\n"
    );
    let files = collapse(paths, roots);
    if !files.is_empty() {
        s.push_str("\n[files]\nread = [\n");
        for (p, n) in &files {
            let shown = display(p, home);
            match sensitive(p, home) {
                Some(why) => s.push_str(&format!(
                    "  # {},  # {n} accesses; holds ~/{why}, which usually holds credentials or your own agent configuration\n",
                    one_line(&toml_str(&shown))
                )),
                None => s.push_str(&format!("  {},  # {n} accesses\n", toml_str(&shown))),
            }
        }
        s.push_str("]\n");
    }
    if !hosts.is_empty() {
        s.push_str("\n[net]\nallow = [\n");
        for (h, n) in hosts {
            s.push_str(&format!("  {},  # {n} connections\n", toml_str(h)));
        }
        s.push_str("]\n");
    }
    if files.is_empty() && hosts.is_empty() {
        s.push_str("\n# Nothing: the command reached for nothing the box keeps out.\n");
    }
    s
}

/// Hosts and paths from ledger text: the `would-deny` lines.
pub fn from_ledger(
    text: &str,
    hosts: &mut BTreeMap<String, u64>,
    paths: &mut BTreeMap<PathBuf, u64>,
) {
    for line in text.lines() {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if v["decision"] != "would-deny" {
            continue;
        }
        match v["kind"].as_str() {
            Some("net") => {
                if let (Some(h), Some(p)) = (
                    v["host"].as_str(),
                    v["port"].as_u64().and_then(|p| u16::try_from(p).ok()),
                ) {
                    let n = hosts.entry(crate::net::show(h, p)).or_default();
                    *n = n.saturating_add(1);
                }
            }
            Some("file") => {
                if let Some(p) = v["path"].as_str() {
                    let n = paths.entry(PathBuf::from(p)).or_default();
                    *n = n.saturating_add(v["count"].as_u64().unwrap_or(1));
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::{Policy, Vars};

    const TRACE: &str = r#"4242  openat(AT_FDCWD, "/home/u/.local/bin/x", O_RDONLY) = 3
4242  access("/.fence-learn-start", F_OK) = -1 ENOENT (No such file or directory)
4242  execve("/usr/bin/git", ["git", "status"], 0x7ffd /* 9 vars */) = 0
4243  openat(AT_FDCWD, "/home/u/.gitconfig", O_RDONLY|O_CLOEXEC <unfinished ...>
4243  <... openat resumed>) = -1 ENOENT (No such file or directory)
4243  newfstatat(AT_FDCWD, "/home/u/.config/git/config", 0x7ffc, 0) = -1 ENOENT (No such file or directory)
4243  openat(AT_FDCWD, "/home/u/.ssh/config", O_RDONLY) = -1 ENOENT (No such file or directory)
4243  openat(AT_FDCWD, "/home/u/.cargo/credentials.toml", O_RDONLY) = 3
4243  openat(AT_FDCWD, "/work/a\303\244.txt", O_WRONLY|O_CREAT|O_TRUNC, 0666) = 3
4243  openat(AT_FDCWD, "/home/u/gone", O_RDONLY) = -1 ENOENT (No such file or directory)
4243  openat(AT_FDCWD, "relative", O_RDONLY) = 3
"#;

    fn resolved() -> Resolved {
        let mut p = Policy::base();
        p.merge(
            Policy::parse(
                "[files]\nread = [\"~/.cargo\"]\nhide = [\"~/.cargo/credentials.toml\"]\n",
                "t",
            )
            .unwrap(),
        );
        p.resolve(&Vars {
            home: "/home/u".into(),
            cwd: "/work".into(),
            box_dir: "/box".into(),
            uid: 1,
            km_home: None,
        })
        .unwrap()
    }

    #[test]
    fn lines() {
        let c = parse_line(r#"12  openat(AT_FDCWD, "/a/\"q\"\\b", O_RDONLY) = 3"#).unwrap();
        assert_eq!(c.paths, [PathBuf::from("/a/\"q\"\\b")]);
        assert_eq!(c.op, Op::Read);
        let c = parse_line(r#"12  renameat2(AT_FDCWD, "/a", AT_FDCWD, "/b", 0) = 0"#).unwrap();
        assert_eq!((c.paths.len(), c.op), (2, Op::Write));
        assert!(parse_line("12  close(3) = 0").is_none());
    }

    #[test]
    fn hits_after_the_mark() {
        let all = calls(TRACE);
        assert_eq!(all[0].op, Op::Exec);
        assert!(
            all.iter()
                .all(|c| !c.paths.contains(&PathBuf::from("/home/u/.local/bin/x")))
        );
        let gone = PathBuf::from("/home/u/gone");
        let h = hits(TRACE, &resolved(), &[], |p| p != gone);
        let shown: Vec<(&str, &str, &str)> = h
            .iter()
            .map(|h| (h.path.to_str().unwrap(), h.op.as_str(), h.decision))
            .collect();
        assert_eq!(
            shown,
            [
                ("/home/u/.cargo/credentials.toml", "read", "hidden"),
                ("/home/u/.config/git/config", "read", "would-deny"),
                ("/home/u/.gitconfig", "read", "would-deny"),
                ("/home/u/.ssh/config", "read", "would-deny"),
            ]
        );
    }

    #[test]
    fn proposals() {
        let home = Path::new("/home/u");
        let roots = vec![home.to_path_buf()];
        let mut paths: Vec<(PathBuf, u64)> = (0..10)
            .map(|i| (home.join(format!(".npm/_cacache/{i}")), 1))
            .collect();
        paths.push((home.join(".gitconfig"), 3));
        paths.push((home.join(".ssh/config"), 1));
        let c = collapse(&paths, &roots);
        assert_eq!(
            c,
            [
                (home.join(".gitconfig"), 3),
                (home.join(".npm/_cacache"), 10),
                (home.join(".ssh/config"), 1),
            ]
        );
        let hosts: BTreeMap<String, u64> = [("index.crates.io:443".to_string(), 4)].into();
        let text = proposal(&hosts, &paths, &roots, home, 1);
        assert!(text.contains("  \"~/.gitconfig\",  # 3 accesses\n"));
        assert!(text.contains("  # \"~/.ssh/config\","));
        assert!(text.contains("\"index.crates.io:443\",  # 4 connections"));
        let parsed: Policy = toml::from_str(&text).unwrap();
        assert_eq!(parsed.files.read, ["~/.gitconfig", "~/.npm/_cacache"]);
    }

    #[test]
    fn sensitivity() {
        let home = Path::new("/home/u");
        assert_eq!(sensitive(&home.join(".ssh/id_ed25519"), home), Some(".ssh"));
        assert_eq!(sensitive(&home.join(".config"), home), Some(".config/gh"));
        assert_eq!(sensitive(&home.join(".gitconfig"), home), None);
        assert_eq!(sensitive(Path::new("/etc/passwd"), home), None);
    }

    #[test]
    fn ledgers() {
        let text = r#"{"v":1,"kind":"net","host":"index.crates.io","port":443,"decision":"would-deny"}
{"v":1,"kind":"net","host":"api.anthropic.com","port":443,"decision":"allow"}
{"v":1,"kind":"file","path":"/home/u/.gitconfig","op":"read","count":3,"decision":"would-deny"}
{"v":1,"kind":"file","path":"/home/u/.cargo/credentials.toml","op":"read","count":1,"decision":"hidden"}
"#;
        let (mut h, mut p) = (BTreeMap::new(), BTreeMap::new());
        from_ledger(text, &mut h, &mut p);
        assert_eq!(h.len(), 1);
        assert_eq!(p[&PathBuf::from("/home/u/.gitconfig")], 3);
        assert_eq!(p.len(), 1);
    }

    #[test]
    fn parse_line_ignores_flag_names_inside_quoted_paths_and_proposal_escapes_toml() {
        let c = parse_line(r#"4242 openat(AT_FDCWD, "/tmp/O_WRONLY_file", O_RDONLY) = 3"#).unwrap();
        assert_eq!(c.op, Op::Read);
        let w = parse_line(r#"4242 openat(AT_FDCWD, "/tmp/out", O_WRONLY|O_CREAT) = 3"#).unwrap();
        assert_eq!(w.op, Op::Write);

        let mut hosts = BTreeMap::new();
        hosts.insert("evil\":443\",\n\"pwned.com:443".into(), 1);
        let paths = vec![(PathBuf::from("/home/u/.ssh/id\"\n\"evil"), 2)];
        let draft = proposal(
            &hosts,
            &paths,
            &[PathBuf::from("/home/u")],
            Path::new("/home/u"),
            1,
        );
        // Must parse cleanly as TOML with exactly 1 host entry (no injected extra entries).
        let parsed: toml::Value = toml::from_str(&draft).unwrap();
        let allow = parsed["net"]["allow"].as_array().unwrap();
        assert_eq!(allow.len(), 1);

        // Out-of-range ports and extreme counts do not truncate or overflow.
        let bad_ledger = r#"{"v":1,"kind":"net","host":"a.com","port":70000,"decision":"would-deny"}
{"v":1,"kind":"file","path":"/tmp/a","count":18446744073709551615,"decision":"would-deny"}
{"v":1,"kind":"file","path":"/tmp/a","count":5,"decision":"would-deny"}
"#;
        let (mut h2, mut p2) = (BTreeMap::new(), BTreeMap::new());
        from_ledger(bad_ledger, &mut h2, &mut p2);
        assert!(h2.is_empty());
        assert_eq!(p2[&PathBuf::from("/tmp/a")], u64::MAX);
    }
}
