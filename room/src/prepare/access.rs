//! SSH access to a workspace: the guest's sshd inputs, fresh workspace-scoped
//! keys, readiness and the generation-bound client configuration.
//!
//! An editor or another caller uses this access; its own parts come through
//! [`crate::prepare::Caller`].
use crate::prepare::{
    Arg, Commands, load,
    make::{checked, pin, write},
    status,
};
use anyhow::{Context, Result, ensure};
use microvm::Artifact;
use serde::Serialize;
use std::collections::BTreeMap;
use std::{
    fs,
    path::{Path, PathBuf},
};
use tokio::process::Command;

/// SSH configuration for precisely one ready workspace generation.
#[derive(Debug, Serialize)]
pub struct Connection {
    /// Private host alias, not a public network address.
    pub host: String,
    /// Pinned SSH executable.
    pub executable: PathBuf,
    /// Generated strict SSH configuration.
    pub config: PathBuf,
    /// Isolated editor profile root.
    pub editor: PathBuf,
}
fn quoted(path: &Path) -> Result<String> {
    let s = path.to_str().context("non UTF-8 SSH path")?;
    ensure!(
        !s.chars().any(char::is_control),
        "control character in SSH path"
    );
    Ok(format!(
        "\"{}\"",
        s.replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('%', "%%")
    ))
}
/// A path quoted for `/bin/sh` inside an ssh configuration (`%` doubled).
pub fn shell(path: &Path) -> Result<String> {
    let s = path.to_str().context("non UTF-8 proxy path")?;
    ensure!(
        !s.chars().any(char::is_control),
        "control character in proxy path"
    );
    let mut out = String::from("'");
    for ch in s.chars() {
        match ch {
            '\'' => out.push_str("'\\''"),
            '\\' => out.push_str("'\\\\'"),
            '%' => out.push_str("%%"),
            _ => out.push(ch),
        }
    }
    out.push('\'');
    Ok(out)
}
/// Atomically publish `bytes` at `path` at most once; if `path` already exists
/// with identical bytes it is accepted, while different bytes fail closed as a
/// conflict. Writing to a private sibling temporary file and hard-linking it
/// into place ensures concurrent callers never observe a half-written file and
/// retries after a mid-materialization crash succeed cleanly.
fn write_or_verify(path: &Path, bytes: &[u8], mode: u32, what: &str) -> Result<()> {
    if path.exists() {
        ensure!(fs::read(path)? == bytes, "conflicting {what}");
        return Ok(());
    }
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .context("invalid target file name")?;
    let temporary = path.with_file_name(format!(
        ".{name}.{}-{}.tmp",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    write(&temporary, bytes, mode)?;
    let linked = fs::hard_link(&temporary, path);
    let _ = fs::remove_file(&temporary);
    match linked {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            ensure!(fs::read(path)? == bytes, "conflicting {what}");
            Ok(())
        }
        Err(error) => Err(error.into()),
    }
}
/// Materialize strict per-generation SSH configuration from fresh workspace keys.
pub fn connection(directory: &Path, commands: &impl Commands) -> Result<Connection> {
    let directory = fs::canonicalize(directory)?;
    let p = load(&directory)?;
    let s = status(&directory)?;
    ensure!(
        s.phase == microvm::workspace::Phase::Ready,
        "workspace is not ready"
    );
    p.config.ssh.read(32 * 1024 * 1024)?;
    let editor = directory.join("editor");
    fs::create_dir_all(&editor)?;
    let host = format!(
        "kai-env-{}-{}",
        &microvm::hash::sha256_bytes(directory.as_os_str().as_encoded_bytes())[..16],
        s.generation
    );
    let config = editor.join(format!("ssh-{}.config", s.generation));
    let known = editor.join(format!("known-hosts-{}", s.generation));
    if !config.exists() || !known.exists() {
        let public = fs::read_to_string(directory.join("inputs/host-key.pub"))?;
        let parts: Vec<_> = public.split_whitespace().collect();
        ensure!(
            parts.len() >= 2 && parts[0] == "ssh-ed25519",
            "invalid workspace host key"
        );
        let known_text = format!("{host} {} {}\n", parts[0], parts[1]);
        write_or_verify(
            &known,
            known_text.as_bytes(),
            0o600,
            "workspace known-hosts",
        )?;
        let mut prefix = String::new();
        for arg in commands.prefix(&directory, "connect") {
            prefix.push(' ');
            prefix.push_str(&match arg {
                Arg::Path(path) => shell(&path)?,
                Arg::Word(word) => {
                    ensure!(
                        !word.is_empty()
                            && word.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'),
                        "unsupported command word"
                    );
                    word.to_owned()
                }
            });
        }
        let proxy = format!(
            "/bin/sh -c 'cd \"$1\" && shift && exec \"$@\"' kai-env-proxy {} {}{prefix} {} --generation {}",
            shell(&directory)?,
            shell(commands.program())?,
            shell(&directory)?,
            s.generation
        );
        let text = format!(
            "Host {host}\n HostName {host}\n HostKeyAlias {host}\n User kai\n Port 2222\n ProxyCommand {proxy}\n IdentityFile {}\n UserKnownHostsFile {}\n GlobalKnownHostsFile /dev/null\n StrictHostKeyChecking yes\n IdentitiesOnly yes\n IdentityAgent none\n BatchMode yes\n PasswordAuthentication no\n KbdInteractiveAuthentication no\n ForwardAgent no\n ForwardX11 no\n ControlMaster no\n",
            quoted(&directory.join("inputs/client-key"))?,
            quoted(&known)?
        );
        write_or_verify(&config, text.as_bytes(), 0o600, "workspace SSH config")?;
    }
    Ok(Connection {
        host,
        executable: p.config.ssh.path,
        config,
        editor,
    })
}
/// Readiness of an access session: sshd's banner on its guest loopback port.
pub(crate) fn readiness() -> microvm::workspace::Readiness {
    microvm::workspace::Readiness {
        port: 2222,
        prefix: "SSH-2.0-".into(),
        timeout_ms: 300_000,
    }
}
/// Generate the workspace-scoped client and host keys in `inputs` with the
/// pinned `ssh-keygen`, and pin the two files the guest receives.
pub(crate) async fn keys(
    keygen: &Path,
    inputs: &Path,
    files: &mut BTreeMap<String, Artifact>,
) -> Result<()> {
    for name in ["client-key", "host-key"] {
        checked(
            Command::new(keygen)
                .args(["-q", "-t", "ed25519", "-N", "", "-C", "workspace", "-f"])
                .arg(inputs.join(name)),
        )
        .await?;
    }
    files.insert("host-key".into(), pin(&inputs.join("host-key"))?);
    files.insert(
        "client-key.pub".into(),
        pin(&inputs.join("client-key.pub"))?,
    );
    Ok(())
}
/// Build the access layer from the caller's access files: shell tools, sshd
/// and the libraries they (and the caller's layers) need.
pub(crate) async fn layer(
    files: &[microvm::spec::GuestFile],
    directory: &Path,
    mksquashfs: &Path,
) -> Result<Artifact> {
    let root = directory.join("access-root");
    fs::create_dir(&root)?;
    for file in files {
        crate::prepare::layer::place(&root, file)?;
    }
    let artifact =
        crate::prepare::layer::squash_with(mksquashfs, &root, &directory.join("access.sqfs"))
            .await?;
    fs::remove_dir_all(root)?;
    Ok(artifact)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_or_verify_is_atomic_idempotent_and_rejects_conflicts() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("ssh-1.config");
        let bytes = b"Host test\n StrictHostKeyChecking yes\n";
        write_or_verify(&target, bytes, 0o600, "test config").unwrap();
        assert_eq!(fs::read(&target).unwrap(), bytes);
        // Identical retry / concurrent winner succeeds without EEXIST.
        write_or_verify(&target, bytes, 0o600, "test config").unwrap();
        // Conflicting content fails closed.
        assert!(write_or_verify(&target, b"other", 0o600, "test config").is_err());
        // No temp files left behind.
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}
