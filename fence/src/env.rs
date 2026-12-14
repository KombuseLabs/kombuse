//! The environment the command gets.
//!
//! Only variables `env.keep` names are passed on, and none `env.drop`
//! names. Then `env.default` fills what is still unset, and `env.set`
//! overrides. Inside the box fence adds the proxy's variables
//! (`HTTPS_PROXY`, `HTTP_PROXY`, `ALL_PROXY`, their lower-case forms and
//! `NO_PROXY`), see [`proxy_vars`].
//!
//! Everything else stays outside: tokens of other services, the sockets of
//! the desktop session, an SSH agent.

use std::ffi::OsString;

use crate::policy::EnvRules;

/// Whether `name` fits `pattern` (a name, or a prefix ending in `*`).
pub fn fits(pattern: &str, name: &str) -> bool {
    match pattern.strip_suffix('*') {
        Some(prefix) => name.starts_with(prefix),
        None => name == pattern,
    }
}

pub fn filter(
    outer: impl IntoIterator<Item = (OsString, OsString)>,
    rules: &EnvRules,
) -> Vec<(OsString, OsString)> {
    let mut out: Vec<(OsString, OsString)> = outer
        .into_iter()
        .filter(|(k, _)| {
            let Some(name) = k.to_str() else { return false };
            rules.keep.iter().any(|p| fits(p, name)) && !rules.drop.iter().any(|p| fits(p, name))
        })
        .collect();
    for (k, v) in &rules.default {
        if !out.iter().any(|(name, _)| name == k.as_str()) {
            out.push((k.into(), v.into()));
        }
    }
    for (k, v) in &rules.set {
        out.retain(|(name, _)| name != k.as_str());
        out.push((k.into(), v.into()));
    }
    out.sort();
    out
}

/// The variables that send HTTP clients through fence's proxy.
pub fn proxy_vars(port: u16) -> Vec<(String, String)> {
    let url = format!("http://127.0.0.1:{port}");
    let mut v = Vec::new();
    for name in ["HTTPS_PROXY", "HTTP_PROXY", "ALL_PROXY"] {
        v.push((name.to_string(), url.clone()));
        v.push((name.to_ascii_lowercase(), url.clone()));
    }
    let local = "localhost,127.0.0.1,::1".to_string();
    v.push(("NO_PROXY".into(), local.clone()));
    v.push(("no_proxy".into(), local));
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_drops_defaults_sets() {
        let rules = EnvRules {
            keep: vec![
                "PATH".into(),
                "LC_*".into(),
                "CLAUDE_*".into(),
                "GIT_AUTHOR_NAME".into(),
            ],
            drop: vec!["CLAUDE_CODE_OAUTH_TOKEN".into()],
            default: [
                ("GIT_AUTHOR_NAME".into(), "km-eval".into()),
                ("B".into(), "b".into()),
            ]
            .into(),
            set: [
                ("TMPDIR".into(), "/tmp".into()),
                ("PATH".into(), "/bin".into()),
            ]
            .into(),
        };
        let outer: Vec<(OsString, OsString)> = [
            ("PATH", "/usr/bin"),
            ("LC_ALL", "C"),
            ("GITHUB_TOKEN", "x"),
            ("CLAUDE_CODE_OAUTH_TOKEN", "y"),
            ("CLAUDE_CONFIG_DIR", "/c"),
            ("GIT_AUTHOR_NAME", "me"),
        ]
        .iter()
        .map(|(k, v)| (k.into(), v.into()))
        .collect();
        let got = filter(outer, &rules);
        let names: Vec<&str> = got.iter().map(|(k, _)| k.to_str().unwrap()).collect();
        assert_eq!(
            names,
            [
                "B",
                "CLAUDE_CONFIG_DIR",
                "GIT_AUTHOR_NAME",
                "LC_ALL",
                "PATH",
                "TMPDIR"
            ]
        );
        let get = |n: &str| got.iter().find(|(k, _)| k == n).unwrap().1.clone();
        assert_eq!(get("GIT_AUTHOR_NAME"), "me");
        assert_eq!(get("PATH"), "/bin");
    }
}
