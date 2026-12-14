//! Policies: what the box lets through, written as TOML.
//!
//! ```toml
//! version = 1                       # optional; fence reads format 1
//!
//! [box]
//! empty = ["~"]                     # an empty, read-only directory in their place
//! scratch = ["/run/user/$UID"]      # an empty, writable directory (memory) in their place
//! tmp_size = "4G"                   # /tmp is always new scratch, capped at this size
//! hide_sockets = ["/run", "/var"]   # every socket found below these is hidden
//!
//! [files]
//! read = ["~/.cargo"]               # let through, read-only, also inside an emptied directory
//! write = ["$CWD"]                  # let through, writable
//! hide = ["~/.cargo/credentials.toml"]  # an empty file or directory in its place
//!
//! [net]
//! allow = ["api.anthropic.com:443"] # host:port the proxy connects to; "*.x.com:443", "host:*"
//! loopback = [8787]                 # ports of the machine's 127.0.0.1, reached under the same address
//!
//! [env]
//! keep = ["PATH", "LC_*"]           # variables passed on; a trailing * matches a prefix
//! drop = ["CLAUDE_CODE_OAUTH_TOKEN"]  # never passed on, even where `keep` matches
//! set = { TMPDIR = "/tmp" }         # always set
//! default = { GIT_AUTHOR_NAME = "km-eval" }  # set where the passed environment has none
//!
//! [syscalls]
//! allow = ["ptrace"]                # names from the filter's list that are let through
//! ```
//!
//! Every section and key is optional; an unknown key is an error, so a typo
//! never widens nor narrows a box unnoticed.
//!
//! **Merging.** A run starts from [`BASE`], adds km's part when it runs
//! under kernel-mesh, then the policy files in the order given, then the
//! paths and hosts of the command line or the task's headers. Lists are
//! appended (duplicates dropped), `set` and `default` take the later value,
//! `tmp_size` the last one given. Nothing removes what an earlier part
//! added: policies only let more through, so a missing policy file makes
//! the box narrower, never wider.
//!
//! **Variables**, in paths and in `env.set`/`env.default` values: a leading
//! `~` (the home directory), `$HOME`, `$CWD` (the working directory),
//! `$BOX` (this run's directory), `$UID`, and under kernel-mesh `$KM_HOME`.
//! `${NAME}` works as well. Any other `$NAME` is an error. Paths must be
//! absolute once expanded; `..` and `.` are resolved by the text alone.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::net::HostRule;

/// The format version fence reads.
pub const FORMAT: u32 = 1;

/// The box every run starts from: the machine read-only, the home directory
/// empty, the working directory writable, a new `/tmp` and runtime
/// directory, sockets hidden, no network, a small environment.
pub const BASE: &str = r#"
[box]
empty = ["~"]
scratch = ["/run/user/$UID"]
tmp_size = "4G"
hide_sockets = ["/run", "/var"]

[files]
write = ["$CWD"]

[env]
keep = [
  "PATH", "HOME", "USER", "LOGNAME", "SHELL", "LANG", "LANGUAGE", "LC_*",
  "TZ", "TERM", "COLORTERM", "NO_COLOR", "XDG_RUNTIME_DIR",
]
"#;

#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<u32>,
    #[serde(default, rename = "box")]
    pub boxed: BoxSection,
    #[serde(default)]
    pub files: Files,
    #[serde(default)]
    pub net: Net,
    #[serde(default)]
    pub env: Env,
    #[serde(default)]
    pub syscalls: Syscalls,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BoxSection {
    #[serde(default)]
    pub empty: Vec<String>,
    #[serde(default)]
    pub scratch: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tmp_size: Option<String>,
    #[serde(default)]
    pub hide_sockets: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Files {
    #[serde(default)]
    pub read: Vec<String>,
    #[serde(default)]
    pub write: Vec<String>,
    #[serde(default)]
    pub hide: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Net {
    #[serde(default)]
    pub allow: Vec<String>,
    #[serde(default)]
    pub loopback: Vec<u16>,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Env {
    #[serde(default)]
    pub keep: Vec<String>,
    #[serde(default)]
    pub drop: Vec<String>,
    #[serde(default)]
    pub set: BTreeMap<String, String>,
    #[serde(default)]
    pub default: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Syscalls {
    #[serde(default)]
    pub allow: Vec<String>,
}

impl Policy {
    /// Parses a policy; `origin` names it in errors.
    pub fn parse(text: &str, origin: &str) -> Result<Policy, String> {
        let p: Policy = toml::from_str(text).map_err(|e| format!("{origin}: {e}"))?;
        if let Some(v) = p.version
            && v != FORMAT
        {
            return Err(format!(
                "{origin}: version {v} is not supported; fence reads version {FORMAT}"
            ));
        }
        Ok(p)
    }

    pub fn load(path: &Path) -> Result<Policy, String> {
        let text =
            std::fs::read_to_string(path).map_err(|e| format!("policy {}: {e}", path.display()))?;
        Policy::parse(&text, &path.display().to_string())
    }

    pub fn base() -> Policy {
        Policy::parse(BASE, "fence's base policy").expect("the base policy parses")
    }

    /// Adds `other` to this policy (see the module docs).
    pub fn merge(&mut self, other: Policy) {
        append(&mut self.boxed.empty, other.boxed.empty);
        append(&mut self.boxed.scratch, other.boxed.scratch);
        if other.boxed.tmp_size.is_some() {
            self.boxed.tmp_size = other.boxed.tmp_size;
        }
        append(&mut self.boxed.hide_sockets, other.boxed.hide_sockets);
        append(&mut self.files.read, other.files.read);
        append(&mut self.files.write, other.files.write);
        append(&mut self.files.hide, other.files.hide);
        append(&mut self.net.allow, other.net.allow);
        for port in other.net.loopback {
            if !self.net.loopback.contains(&port) {
                self.net.loopback.push(port);
            }
        }
        append(&mut self.env.keep, other.env.keep);
        append(&mut self.env.drop, other.env.drop);
        self.env.set.extend(other.env.set);
        self.env.default.extend(other.env.default);
        append(&mut self.syscalls.allow, other.syscalls.allow);
    }

    pub fn to_toml(&self) -> String {
        toml::to_string(self).expect("a policy serializes")
    }

    /// Expands the variables and checks the policy as a whole.
    pub fn resolve(&self, vars: &Vars) -> Result<Resolved, String> {
        let paths = |list: &[String]| -> Result<Vec<PathBuf>, String> {
            let mut out: Vec<PathBuf> = Vec::new();
            for s in list {
                let p = vars.path(s)?;
                if !out.contains(&p) {
                    out.push(p);
                }
            }
            Ok(out)
        };
        let empty = paths(&self.boxed.empty)?;
        let tmp = PathBuf::from("/tmp");
        let scratch: Vec<PathBuf> = paths(&self.boxed.scratch)?
            .into_iter()
            .filter(|p| *p != tmp)
            .collect();
        let read = paths(&self.files.read)?;
        let write = paths(&self.files.write)?;
        let hide = paths(&self.files.hide)?;
        let hide_sockets = paths(&self.boxed.hide_sockets)?;

        let root = Path::new("/");
        let mut roots: Vec<&PathBuf> = empty.iter().chain(&scratch).collect();
        roots.push(&tmp);
        for r in empty.iter().chain(&scratch) {
            if r == root {
                return Err("the box cannot empty /".into());
            }
        }
        for w in &write {
            if w == root {
                return Err("/ cannot be writable".into());
            }
            if let Some(r) = roots.iter().find(|r| r.starts_with(w)) {
                return Err(format!(
                    "the writable path {} holds {}, which the box empties",
                    w.display(),
                    r.display()
                ));
            }
            if let Some(h) = hide.iter().find(|h| w.starts_with(h)) {
                return Err(format!(
                    "the writable path {} lies in {}, which the policy hides",
                    w.display(),
                    h.display()
                ));
            }
        }
        for p in &read {
            if let Some(r) = roots.iter().find(|r| r.starts_with(p) && **r != p) {
                return Err(format!(
                    "the path {} holds {}, which the box empties; let through what is needed inside it",
                    p.display(),
                    r.display()
                ));
            }
            if let Some(h) = hide.iter().find(|h| p.starts_with(h) && *h != p) {
                return Err(format!(
                    "the path {} lies in {}, which the policy hides",
                    p.display(),
                    h.display()
                ));
            }
        }

        let tmp_bytes = match &self.boxed.tmp_size {
            Some(s) => parse_size(s)?,
            None => 4 << 30,
        };
        let mut net = Vec::new();
        for s in &self.net.allow {
            net.push(s.parse::<HostRule>()?);
        }
        if self.net.loopback.contains(&0) {
            return Err("net.loopback: 0 is not a port".into());
        }
        if self.net.loopback.len() >= crate::fdpass::MAX_FDS {
            return Err(format!(
                "net.loopback: at most {} ports",
                crate::fdpass::MAX_FDS - 1
            ));
        }
        for name in &self.syscalls.allow {
            if !crate::seccomp::known(name) {
                return Err(format!(
                    "syscalls.allow: {name} is not on the filter's list ({})",
                    crate::seccomp::names().join(", ")
                ));
            }
        }
        for pattern in self.env.keep.iter().chain(&self.env.drop) {
            let name = pattern.strip_suffix('*').unwrap_or(pattern);
            if !(name.is_empty() && pattern == "*" || valid_name(name)) {
                return Err(format!("env: {pattern} is not a variable name or prefix*"));
            }
        }
        let mut set = BTreeMap::new();
        for (k, v) in &self.env.set {
            check_name(k)?;
            set.insert(k.clone(), vars.expand(v)?);
        }
        let mut default = BTreeMap::new();
        for (k, v) in &self.env.default {
            check_name(k)?;
            default.insert(k.clone(), vars.expand(v)?);
        }

        Ok(Resolved {
            empty,
            scratch,
            tmp_bytes,
            hide_sockets,
            read,
            write,
            hide,
            net,
            loopback: self.net.loopback.clone(),
            env: EnvRules {
                keep: self.env.keep.clone(),
                drop: self.env.drop.clone(),
                set,
                default,
            },
            syscalls_allow: self.syscalls.allow.clone(),
        })
    }
}

fn append(a: &mut Vec<String>, b: Vec<String>) {
    for x in b {
        if !a.contains(&x) {
            a.push(x);
        }
    }
}

fn valid_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    matches!(bytes.next(), Some(b) if b.is_ascii_alphabetic() || b == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn check_name(name: &str) -> Result<(), String> {
    if valid_name(name) {
        Ok(())
    } else {
        Err(format!("env: {name} is not a variable name"))
    }
}

/// `4G`, `512M`, `64K` or a number of bytes.
pub fn parse_size(s: &str) -> Result<u64, String> {
    let t = s.trim();
    let (num, mult) = match t.char_indices().last() {
        Some((i, 'G' | 'g')) => (&t[..i], 1u64 << 30),
        Some((i, 'M' | 'm')) => (&t[..i], 1 << 20),
        Some((i, 'K' | 'k')) => (&t[..i], 1 << 10),
        _ => (t, 1),
    };
    num.trim()
        .parse::<u64>()
        .ok()
        .and_then(|n| n.checked_mul(mult))
        .filter(|n| *n > 0)
        .ok_or_else(|| format!("box.tmp_size: {s} is not a size such as 4G or 512M"))
}

/// The policy with its variables expanded and checked.
#[derive(Clone, Debug, PartialEq)]
pub struct Resolved {
    pub empty: Vec<PathBuf>,
    pub scratch: Vec<PathBuf>,
    pub tmp_bytes: u64,
    pub hide_sockets: Vec<PathBuf>,
    pub read: Vec<PathBuf>,
    pub write: Vec<PathBuf>,
    pub hide: Vec<PathBuf>,
    pub net: Vec<HostRule>,
    pub loopback: Vec<u16>,
    pub env: EnvRules,
    pub syscalls_allow: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct EnvRules {
    pub keep: Vec<String>,
    pub drop: Vec<String>,
    pub set: BTreeMap<String, String>,
    pub default: BTreeMap<String, String>,
}

impl Resolved {
    /// The directories the box replaces with empty ones, `/tmp` included.
    pub fn roots(&self) -> Vec<PathBuf> {
        let mut r: Vec<PathBuf> = self.empty.iter().chain(&self.scratch).cloned().collect();
        r.push(PathBuf::from("/tmp"));
        r
    }

    /// Whether a path of the machine is there in the box, under the same
    /// name: outside the emptied directories, or below a path let through,
    /// and not hidden.
    pub fn visible(&self, p: &Path) -> bool {
        if self.hide.iter().any(|h| p.starts_with(h)) {
            return false;
        }
        let emptied = self.roots().iter().any(|r| p.starts_with(r));
        !emptied
            || self
                .read
                .iter()
                .chain(&self.write)
                .any(|x| p.starts_with(x))
    }
}

/// The values the variables stand for.
#[derive(Clone, Debug)]
pub struct Vars {
    pub home: PathBuf,
    pub cwd: PathBuf,
    pub box_dir: PathBuf,
    pub uid: u32,
    pub km_home: Option<PathBuf>,
}

impl Vars {
    fn var(&self, name: &str) -> Result<String, String> {
        let p = match name {
            "HOME" => &self.home,
            "CWD" => &self.cwd,
            "BOX" => &self.box_dir,
            "UID" => return Ok(self.uid.to_string()),
            "KM_HOME" => match &self.km_home {
                Some(p) => p,
                None => return Err("$KM_HOME is only known under kernel-mesh (--km)".into()),
            },
            _ => {
                return Err(format!(
                    "${name} is not a variable fence knows (HOME, CWD, BOX, UID, KM_HOME)"
                ));
            }
        };
        Ok(p.to_string_lossy().into_owned())
    }

    pub fn expand(&self, s: &str) -> Result<String, String> {
        let mut out = String::new();
        let mut rest = s;
        if s == "~" {
            return self.var("HOME");
        }
        if let Some(r) = s.strip_prefix("~/") {
            out.push_str(&self.var("HOME")?);
            out.push('/');
            rest = r;
        }
        while let Some(i) = rest.find('$') {
            out.push_str(&rest[..i]);
            let after = &rest[i + 1..];
            let (name, tail) = if let Some(inner) = after.strip_prefix('{') {
                let end = inner
                    .find('}')
                    .ok_or_else(|| format!("{s}: ${{ without }}"))?;
                (&inner[..end], &inner[end + 1..])
            } else {
                let end = after
                    .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                    .unwrap_or(after.len());
                (&after[..end], &after[end..])
            };
            if name.is_empty() {
                return Err(format!("{s}: $ without a variable name"));
            }
            out.push_str(&self.var(name)?);
            rest = tail;
        }
        out.push_str(rest);
        Ok(out)
    }

    /// Expands a path and resolves `.` and `..` by its text.
    pub fn path(&self, s: &str) -> Result<PathBuf, String> {
        let e = self.expand(s)?;
        let p = PathBuf::from(&e);
        if !p.is_absolute() {
            return Err(format!("{s} is not an absolute path"));
        }
        Ok(normalize(&p))
    }
}

/// Resolves `.` and `..` without touching the file system.
pub fn normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::RootDir => out.push("/"),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(n) => out.push(n),
            Component::Prefix(_) => {}
        }
    }
    out
}

/// `path` written for people: `~/x` below the home directory.
pub fn display(path: &Path, home: &Path) -> String {
    match path.strip_prefix(home) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".into(),
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => path.display().to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vars() -> Vars {
        Vars {
            home: "/home/u".into(),
            cwd: "/work/case".into(),
            box_dir: "/home/u/.km/var/fence/s1".into(),
            uid: 1000,
            km_home: Some("/home/u/.km".into()),
        }
    }

    #[test]
    fn base_resolves() {
        let r = Policy::base().resolve(&vars()).unwrap();
        assert_eq!(r.empty, [PathBuf::from("/home/u")]);
        assert_eq!(r.scratch, [PathBuf::from("/run/user/1000")]);
        assert_eq!(r.write, [PathBuf::from("/work/case")]);
        assert_eq!(r.tmp_bytes, 4 << 30);
        assert!(r.net.is_empty());
    }

    #[test]
    fn variables() {
        let v = vars();
        assert_eq!(v.expand("~").unwrap(), "/home/u");
        assert_eq!(v.expand("~/.cargo").unwrap(), "/home/u/.cargo");
        assert_eq!(
            v.expand("$BOX/claude").unwrap(),
            "/home/u/.km/var/fence/s1/claude"
        );
        assert_eq!(v.expand("${KM_HOME}/bin").unwrap(), "/home/u/.km/bin");
        assert_eq!(v.expand("/run/user/$UID").unwrap(), "/run/user/1000");
        assert!(v.expand("$SECRET").unwrap_err().contains("not a variable"));
        assert!(v.path("relative/x").is_err());
        assert_eq!(
            v.path("~/a/../b/./c").unwrap(),
            PathBuf::from("/home/u/b/c")
        );
        let mut nokm = vars();
        nokm.km_home = None;
        assert!(nokm.expand("$KM_HOME").unwrap_err().contains("--km"));
    }

    #[test]
    fn merge_appends_and_overrides() {
        let mut p = Policy::base();
        p.merge(
            Policy::parse(
                "[files]\nread = [\"~/.cargo\"]\nwrite = [\"$CWD\"]\n[env]\nset = { A = \"1\" }\n[box]\ntmp_size = \"1G\"\n",
                "t",
            )
            .unwrap(),
        );
        p.merge(Policy::parse("[env]\nset = { A = \"2\" }\n", "t").unwrap());
        assert_eq!(p.files.write, ["$CWD"]);
        assert_eq!(p.files.read, ["~/.cargo"]);
        assert_eq!(p.env.set["A"], "2");
        assert_eq!(p.boxed.tmp_size.as_deref(), Some("1G"));
    }

    #[test]
    fn unknown_keys_and_versions_are_errors() {
        assert!(Policy::parse("[files]\nreed = []\n", "t").is_err());
        assert!(
            Policy::parse("version = 2\n", "t")
                .unwrap_err()
                .contains("version 2")
        );
        assert!(Policy::parse("version = 1\n", "t").is_ok());
    }

    #[test]
    fn checks() {
        let check = |toml: &str| {
            let mut p = Policy::base();
            p.merge(Policy::parse(toml, "t").unwrap());
            p.resolve(&vars())
        };
        assert!(check("[files]\nwrite = [\"/\"]\n").is_err());
        assert!(
            check("[files]\nwrite = [\"/home\"]\n")
                .unwrap_err()
                .contains("holds /home/u")
        );
        assert!(check("[files]\nread = [\"/home\"]\n").is_err());
        assert!(check("[files]\nread = [\"~\"]\n").is_ok());
        assert!(check("[files]\nwrite = [\"~/x\"]\nhide = [\"~\"]\n").is_err());
        assert!(check("[box]\nempty = [\"/\"]\n").is_err());
        assert!(check("[net]\nallow = [\"example.com\"]\n").is_err());
        assert!(check("[syscalls]\nallow = [\"reboot\"]\n").is_ok());
        assert!(check("[syscalls]\nallow = [\"read\"]\n").is_err());
        assert!(check("[env]\nkeep = [\"BAD-NAME\"]\n").is_err());
        assert!(check("[box]\ntmp_size = \"lots\"\n").is_err());
    }

    #[test]
    fn sizes() {
        assert_eq!(parse_size("4G").unwrap(), 4 << 30);
        assert_eq!(parse_size("512M").unwrap(), 512 << 20);
        assert_eq!(parse_size("1000").unwrap(), 1000);
        assert!(parse_size("0").is_err());
    }

    #[test]
    fn visibility() {
        let mut p = Policy::base();
        p.merge(
            Policy::parse(
                "[files]\nread = [\"~/.cargo\"]\nhide = [\"~/.cargo/credentials.toml\"]\n",
                "t",
            )
            .unwrap(),
        );
        let r = p.resolve(&vars()).unwrap();
        assert!(r.visible(Path::new("/usr/bin/git")));
        assert!(!r.visible(Path::new("/home/u/.ssh/id_ed25519")));
        assert!(r.visible(Path::new("/home/u/.cargo/bin/cargo")));
        assert!(!r.visible(Path::new("/home/u/.cargo/credentials.toml")));
        assert!(r.visible(Path::new("/work/case/src/lib.rs")));
        assert!(!r.visible(Path::new("/tmp/x")));
    }

    #[test]
    fn display_paths() {
        assert_eq!(
            display(Path::new("/home/u/.npm"), Path::new("/home/u")),
            "~/.npm"
        );
        assert_eq!(display(Path::new("/etc/x"), Path::new("/home/u")), "/etc/x");
    }
}
