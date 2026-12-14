//! Running under kernel-mesh (`fence run --km`), as a `wrap.d` entry.
//!
//! km-run starts the wrapper chain with the task's terms in `KM_*`
//! variables. With `--km` fence reads them:
//!
//! - `KM_HOME` and `KM_SESSION_ID` are required.
//! - `$KM_HOME` is emptied like the home directory; `$KM_HOME/bin` and the
//!   directories of `KM_CONFIG_PATH` (default `$KM_HOME/config`) are let
//!   through read-only, and `KM_*` variables are passed on. Sessions,
//!   evals and the spool are not there.
//! - Policy fragments `fence.d/<name>.toml` in the directories of
//!   `KM_CONFIG_PATH` are merged in byte order of their names, with km's
//!   drop-in rules: an earlier directory's file hides a later one of the
//!   same name, and an empty file or a link to `/dev/null` masks it.
//! - The headers `X-Fence-Read`, `X-Fence-Hide`, `X-Fence-Net` and
//!   `X-Fence-Loopback` (`KM_X_FENCE_READ`, …; repeatable) add paths to
//!   `files.read` and `files.hide`, hosts to `net.allow` and ports to
//!   `net.loopback`, from a `.model` file, `settings` or a task, or set by a
//!   `wrap.d` entry before fence. No header makes anything writable.
//! - The run's directory is `$KM_HOME/var/fence/<session id>` unless
//!   `--box` names one; the ledger is the session's sidecar
//!   `$KM_HOME/sessions/<session id>.x-fence.jsonl`.
//! - The session gets an `x-fence.start` event before the command's first
//!   output and an `x-fence.end` event after its last, on stdout; refused
//!   hosts appear as lines on stderr, which km records as `stderr` events.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::policy::Policy;

#[derive(Clone, Debug)]
pub struct Km {
    pub home: PathBuf,
    pub session: String,
    pub config_path: Vec<PathBuf>,
}

fn expand_tilde(s: &str, home: &Path) -> PathBuf {
    match s.strip_prefix("~/") {
        Some(rest) => home.join(rest),
        None if s == "~" => home.to_path_buf(),
        None => PathBuf::from(s),
    }
}

impl Km {
    pub fn from_env(user_home: &Path) -> Result<Km, String> {
        let home = std::env::var("KM_HOME").map_err(|_| "--km: KM_HOME is not set".to_string())?;
        let home = expand_tilde(&home, user_home)
            .canonicalize()
            .map_err(|e| format!("--km: KM_HOME {home}: {e}"))?;
        let session = std::env::var("KM_SESSION_ID")
            .map_err(|_| "--km: KM_SESSION_ID is not set".to_string())?;
        if session.is_empty()
            || !session
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
            || session.starts_with('.')
        {
            return Err(format!(
                "--km: KM_SESSION_ID {session:?} is not a session id"
            ));
        }
        let config_path = match std::env::var("KM_CONFIG_PATH") {
            Ok(v) if !v.trim().is_empty() => v
                .split(':')
                .filter(|s| !s.is_empty())
                .map(|s| expand_tilde(s, user_home))
                .collect(),
            _ => vec![home.join("config")],
        };
        Ok(Km {
            home,
            session,
            config_path,
        })
    }

    /// km's part of the policy.
    pub fn policy(&self) -> Policy {
        let mut p = Policy::default();
        p.boxed.empty.push("$KM_HOME".into());
        p.files.read.push("$KM_HOME/bin".into());
        for dir in &self.config_path {
            p.files.read.push(dir.to_string_lossy().into_owned());
        }
        p.env.keep.push("KM_*".into());
        p
    }

    /// The `fence.d/*.toml` fragments, in the order they apply.
    pub fn dropins(&self) -> Result<Vec<(PathBuf, Policy)>, String> {
        let mut chosen: BTreeMap<String, PathBuf> = BTreeMap::new();
        for dir in &self.config_path {
            let d = dir.join("fence.d");
            let Ok(entries) = std::fs::read_dir(&d) else {
                continue;
            };
            for e in entries.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                let Some(stem) = name.strip_suffix(".toml") else {
                    continue;
                };
                if stem.is_empty()
                    || !stem
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
                {
                    continue;
                }
                chosen.entry(name).or_insert_with(|| e.path());
            }
        }
        let mut out = Vec::new();
        for path in chosen.into_values() {
            let masked = std::fs::read_link(&path).is_ok_and(|t| t == Path::new("/dev/null"))
                || std::fs::metadata(&path).is_ok_and(|m| m.len() == 0);
            if masked {
                continue;
            }
            let p = Policy::load(&path)?;
            out.push((path, p));
        }
        Ok(out)
    }

    /// What the task's `X-Fence-*` headers add, read from the environment;
    /// a `wrap.d` entry before fence may set them too (`40-prxy` sets
    /// `KM_X_FENCE_LOOPBACK` to the port its prxy listens on).
    pub fn headers() -> Result<Policy, String> {
        let lines = |name: &str| -> Vec<String> {
            std::env::var(name)
                .unwrap_or_default()
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .map(String::from)
                .collect()
        };
        let mut p = Policy::default();
        p.files.read = lines("KM_X_FENCE_READ");
        p.files.hide = lines("KM_X_FENCE_HIDE");
        p.net.allow = lines("KM_X_FENCE_NET");
        for l in lines("KM_X_FENCE_LOOPBACK") {
            let port = l
                .parse::<u16>()
                .ok()
                .filter(|p| *p > 0)
                .ok_or_else(|| format!("X-Fence-Loopback: {l} is not a port"))?;
            if !p.net.loopback.contains(&port) {
                p.net.loopback.push(port);
            }
        }
        Ok(p)
    }

    pub fn box_dir(&self) -> PathBuf {
        self.home.join("var/fence").join(&self.session)
    }

    pub fn sidecar(&self) -> PathBuf {
        self.home
            .join("sessions")
            .join(format!("{}.x-fence.jsonl", self.session))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dropins_hide_and_mask() {
        let t = tempfile::tempdir().unwrap();
        let user = t.path().join("user");
        let team = t.path().join("team");
        for d in [&user, &team] {
            std::fs::create_dir_all(d.join("fence.d")).unwrap();
        }
        std::fs::write(
            user.join("fence.d/10-a.toml"),
            "[net]\nallow = [\"a.com:443\"]\n",
        )
        .unwrap();
        std::fs::write(
            team.join("fence.d/10-a.toml"),
            "[net]\nallow = [\"team.com:443\"]\n",
        )
        .unwrap();
        std::fs::write(
            team.join("fence.d/05-b.toml"),
            "[files]\nread = [\"/opt\"]\n",
        )
        .unwrap();
        std::fs::write(user.join("fence.d/20-c.toml"), "").unwrap();
        std::fs::write(
            team.join("fence.d/20-c.toml"),
            "[net]\nallow = [\"c.com:1\"]\n",
        )
        .unwrap();
        std::fs::write(user.join("fence.d/x.toml.bak"), "garbage").unwrap();
        let km = Km {
            home: t.path().join("km"),
            session: "s1".into(),
            config_path: vec![user.clone(), team.clone()],
        };
        let got = km.dropins().unwrap();
        let names: Vec<String> = got
            .iter()
            .map(|(p, _)| p.strip_prefix(t.path()).unwrap().display().to_string())
            .collect();
        assert_eq!(names, ["team/fence.d/05-b.toml", "user/fence.d/10-a.toml"]);
        assert_eq!(got[1].1.net.allow, ["a.com:443"]);
    }

    #[test]
    fn paths() {
        let km = Km {
            home: "/k".into(),
            session: "abc".into(),
            config_path: vec!["/k/config".into()],
        };
        assert_eq!(km.box_dir(), PathBuf::from("/k/var/fence/abc"));
        assert_eq!(km.sidecar(), PathBuf::from("/k/sessions/abc.x-fence.jsonl"));
        let p = km.policy();
        assert_eq!(p.files.read, ["$KM_HOME/bin", "/k/config"]);
    }
}
