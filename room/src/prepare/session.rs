//! Inputs of one session of a prepared copy: ports out of the guest and
//! environment variables that change from start to start, such as the route
//! to a model proxy on the host and its temporary placeholder.
//!
//! [`start`](crate::prepare::start) hands them to the owner it spawns in
//! `session.json` of the prepared directory (mode 0600), bound to the start's
//! request id. The owner ([`own`](crate::prepare::own)) reads them for that
//! request only, writes the variables as `session-env.sh` (0600) and gives
//! both to `microvm::workspace::own_session`: the ports join the frozen
//! session's ways out, the file lies at `/job/session-env.sh` in the guest,
//! on the job drive, which is never checked in. The frozen guest environment
//! (`/job/user-env.sh`) sources it last, so login shells, the editor's
//! terminals and setup hooks see it. Neither file outlives the owner, and
//! nothing of it reaches the prepared record or the workspace's snapshot.
//!
//! A session's egress is the way out granted at this start
//! (`ways_out.egress` as it stands then); it takes the place of anything
//! the copy's profile names. With one, `session-env.sh` also points the
//! shells at the egress proxy on the guest's `127.0.0.1:3128`
//! (`HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY`, `NO_PROXY`, upper and lower
//! case); without one it names no proxy, and nothing reaches out.
use crate::prepare::bootstrap::quote;
use anyhow::{Context, Result, ensure};
use microvm::spec::{Egress, GuestFile, Owner, Port};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

/// The handoff file in the prepared directory.
pub const FILE: &str = "session.json";
/// The variables' file in the prepared directory.
pub const ENV_FILE: &str = "session-env.sh";
/// Where the variables lie in the guest.
pub const GUEST_ENV: &str = "/job/session-env.sh";

/// What one session adds.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Session {
    /// Ports out of the guest, beside the frozen ones.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ports: Vec<Port>,
    /// Environment variables of the session's shells.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// The egress granted at this start, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub egress: Option<Egress>,
    /// Who started this session: the name the running machine is listed
    /// by (`microvm::machines`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<Owner>,
}

impl Session {
    /// Whether the session adds nothing.
    pub fn is_empty(&self) -> bool {
        self.ports.is_empty()
            && self.env.is_empty()
            && self.egress.is_none()
            && self.owner.is_none()
    }

    /// Refuse a variable a shell cannot take as written.
    pub fn check(&self) -> Result<()> {
        ensure!(self.ports.len() <= 4, "a session adds at most four ports");
        ensure!(self.env.len() <= 64, "a session adds at most 64 variables");
        if let Some(egress) = &self.egress {
            ensure!(
                egress.allow.len() <= 256 && egress.allow.iter().all(|a| a.len() <= 260),
                "a session's egress names at most 256 hosts"
            );
        }
        if let Some(owner) = &self.owner {
            owner.validate()?;
        }
        for (key, value) in &self.env {
            ensure!(
                !key.is_empty()
                    && key.len() <= 128
                    && key.bytes().enumerate().all(|(i, b)| b == b'_'
                        || b.is_ascii_alphabetic()
                        || (i > 0 && b.is_ascii_digit()))
                    && value.len() <= 4096
                    && !value.contains('\0'),
                "unsupported session variable {key:?}"
            );
        }
        Ok(())
    }

    /// The variables as the guest's shells source them: the egress's proxy
    /// variables when there is one, then the session's own.
    pub fn script(&self) -> String {
        let mut text = String::from("# This session's environment; not checked in.\n");
        if self.egress.is_some() {
            for (key, value) in microvm::egress::guest_env() {
                text.push_str(&format!("export {key}={}\n", quote(&value)));
            }
        }
        for (key, value) in &self.env {
            text.push_str(&format!("export {key}={}\n", quote(value)));
        }
        text
    }

    /// Whether the session gives the guest's shells a file of variables.
    fn has_script(&self) -> bool {
        !self.env.is_empty() || self.egress.is_some()
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Handoff {
    request_id: String,
    #[serde(flatten)]
    session: Session,
}

/// Hand `session` to the owner of `request_id`, replacing an earlier one.
pub(crate) fn hand(directory: &Path, request_id: &str, session: &Session) -> Result<()> {
    session.check()?;
    let path = directory.join(FILE);
    let part = directory.join(format!(".{FILE}.part"));
    let _ = fs::remove_file(&part);
    let text = serde_json::to_vec(&Handoff {
        request_id: request_id.into(),
        session: session.clone(),
    })?;
    crate::prepare::write(&part, &text, 0o600)?;
    fs::rename(&part, &path)?;
    Ok(())
}

/// The owner's side: the session handed for `request_id` as microvm's
/// inputs, or none. A handoff for another request is left alone.
pub(crate) fn take(directory: &Path, request_id: &str) -> Result<microvm::workspace::Session> {
    let path = directory.join(FILE);
    let text = match fs::read(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Default::default()),
        Err(e) => return Err(e).context(FILE),
    };
    ensure!(text.len() <= 256 * 1024, "{FILE} is too large");
    let handoff: Handoff = serde_json::from_slice(&text).context(FILE)?;
    if handoff.request_id != request_id {
        return Ok(Default::default());
    }
    handoff.session.check()?;
    let mut files = vec![];
    if handoff.session.has_script() {
        let env = directory.join(ENV_FILE);
        let _ = fs::remove_file(&env);
        crate::prepare::write(&env, handoff.session.script().as_bytes(), 0o600)?;
        files.push(GuestFile {
            guest_path: GUEST_ENV.into(),
            artifact: crate::prepare::pin(&env)?,
        });
    }
    Ok(microvm::workspace::Session {
        ports: handoff.session.ports,
        files,
        egress: handoff.session.egress,
        owner: handoff.session.owner,
    })
}

/// Remove what a session left in the prepared directory.
pub(crate) fn clear(directory: &Path) {
    let _ = fs::remove_file(directory.join(FILE));
    let _ = fs::remove_file(directory.join(ENV_FILE));
}

/// [`clear`], only when the handoff belongs to `request_id`: a handoff written
/// for another request is left untouched for its own owner to take and clear.
pub(crate) fn clear_for(directory: &Path, request_id: &str) {
    let owned = fs::read(directory.join(FILE))
        .ok()
        .and_then(|text| serde_json::from_slice::<Handoff>(&text).ok())
        .is_some_and(|handoff| handoff.request_id == request_id);
    if owned {
        clear(directory);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use microvm::spec::PortTarget;

    fn session() -> Session {
        Session {
            ports: vec![Port {
                guest: 8787,
                to: PortTarget::Tcp("127.0.0.1:41000".into()),
            }],
            env: BTreeMap::from([("ANTHROPIC_API_KEY".into(), "it's a placeholder".into())]),
            egress: None,
            owner: Some(Owner::new("room", "workspace", "w-1").labelled("project / copy")),
        }
    }

    #[test]
    fn a_handoff_reaches_only_the_owner_of_its_request() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path();
        hand(dir, "start-1", &session()).unwrap();
        use std::os::unix::fs::PermissionsExt;
        let mode = |name: &str| fs::metadata(dir.join(name)).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(FILE), 0o600);
        assert_eq!(take(dir, "start-2").unwrap(), Default::default());
        let inputs = take(dir, "start-1").unwrap();
        assert_eq!(inputs.ports, session().ports);
        assert_eq!(inputs.owner, session().owner);
        assert_eq!(inputs.files.len(), 1);
        assert_eq!(inputs.files[0].guest_path, GUEST_ENV);
        assert_eq!(mode(ENV_FILE), 0o600);
        assert_eq!(
            fs::read_to_string(dir.join(ENV_FILE)).unwrap(),
            "# This session's environment; not checked in.\nexport ANTHROPIC_API_KEY='it'\\''s a placeholder'\n"
        );
        clear(dir);
        assert!(!dir.join(FILE).exists() && !dir.join(ENV_FILE).exists());
        assert_eq!(take(dir, "start-1").unwrap(), Default::default());
    }

    #[test]
    fn clear_for_removes_matching_owner_only_handoff_and_preserves_other_requests() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path();
        let owner_only = Session {
            owner: Some(Owner::new("room", "workspace", "w-1")),
            ..Session::default()
        };
        hand(dir, "start-1", &owner_only).unwrap();
        assert!(dir.join(FILE).exists());
        // Different request id must NOT clear start-1's handoff.
        clear_for(dir, "start-2");
        assert!(dir.join(FILE).exists());
        // Matching request id clears it cleanly.
        clear_for(dir, "start-1");
        assert!(!dir.join(FILE).exists());
    }

    #[test]
    fn a_grant_reaches_the_start_it_was_made_before_and_leaves_with_it() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path();
        let proxies = |dir: &Path| {
            let path = dir.join(ENV_FILE);
            if !path.exists() {
                return String::new();
            }
            let out = std::process::Command::new("/bin/sh")
                .arg("-c")
                .arg(". \"$1\"; printf '%s|%s|%s|%s' \"${HTTPS_PROXY-}\" \"${http_proxy-}\" \"${NO_PROXY-}\" \"${ANTHROPIC_API_KEY-}\"")
                .arg("sh")
                .arg(&path)
                .env_clear()
                .output()
                .unwrap();
            assert!(out.status.success());
            String::from_utf8(out.stdout).unwrap()
        };
        let grant = Egress {
            allow: vec!["example.com:443".into()],
            learn: false,
        };
        // First start: no grant, no egress and no proxy.
        let first = session();
        hand(dir, "start-1", &first).unwrap();
        let inputs = take(dir, "start-1").unwrap();
        assert_eq!(inputs.egress, None);
        assert_eq!(proxies(dir), "|||it's a placeholder");
        clear(dir);
        // A grant made before the second start reaches it.
        let second = Session {
            egress: Some(grant.clone()),
            ..session()
        };
        hand(dir, "start-2", &second).unwrap();
        let inputs = take(dir, "start-2").unwrap();
        assert_eq!(inputs.egress, Some(grant.clone()));
        assert_eq!(
            proxies(dir),
            "http://127.0.0.1:3128|http://127.0.0.1:3128|localhost,127.0.0.1,::1|it's a placeholder"
        );
        clear(dir);
        // A grant alone still gives the shells their proxy.
        let only = Session {
            egress: Some(grant),
            ..Session::default()
        };
        assert!(!only.is_empty());
        hand(dir, "start-3", &only).unwrap();
        let inputs = take(dir, "start-3").unwrap();
        assert_eq!(inputs.files.len(), 1);
        assert!(proxies(dir).starts_with("http://127.0.0.1:3128|"));
        clear(dir);
        // Removed again: the next start names no proxy.
        hand(dir, "start-4", &first).unwrap();
        let inputs = take(dir, "start-4").unwrap();
        assert_eq!(inputs.egress, None);
        assert_eq!(proxies(dir), "|||it's a placeholder");
    }

    #[test]
    fn variables_a_shell_cannot_take_are_refused() {
        for key in ["", "1A", "A-B", "A B"] {
            let mut s = Session::default();
            s.env.insert(key.into(), "x".into());
            assert!(s.check().is_err(), "{key:?}");
        }
        let mut s = Session::default();
        s.env.insert("A".into(), "x\0y".into());
        assert!(s.check().is_err());
        let t = tempfile::tempdir().unwrap();
        assert!(hand(t.path(), "r", &s).is_err());
        assert!(!t.path().join(FILE).exists());
    }

    #[test]
    fn the_script_runs_in_a_shell() {
        let t = tempfile::tempdir().unwrap();
        let mut s = session();
        s.env.insert("B".into(), "$HOME `x` \"q\"".into());
        let path = t.path().join("env.sh");
        fs::write(&path, s.script()).unwrap();
        let out = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(". \"$1\"; printf '%s|%s' \"$ANTHROPIC_API_KEY\" \"$B\"")
            .arg("sh")
            .arg(&path)
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8(out.stdout).unwrap(),
            "it's a placeholder|$HOME `x` \"q\""
        );
    }
}
