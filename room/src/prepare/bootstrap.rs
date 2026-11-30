//! Trusted guest bootstrap: root infrastructure, unprivileged setup and login.
//! A caller contributes its root lines ([`crate::prepare::Caller::bootstrap`]); the
//! rest is the workspace's own: users, setup markers and sshd.
use anyhow::{Result, ensure};
use room::definition::{Command, Resolved};
use std::collections::BTreeMap;

pub(crate) fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}
fn command(command: &Command) -> String {
    match command {
        Command::Shell(text) => format!("/bin/sh -c {}", quote(text)),
        Command::Argv(args) => args.iter().map(|a| quote(a)).collect::<Vec<_>>().join(" "),
    }
}
/// The guest's host name for a copy of `name` (the definition's `name`): a
/// DNS label, lower-case letters, digits and inner `-`, at most 63 bytes;
/// `workspace` when nothing of the name is left.
pub(crate) fn host_name(name: &str) -> String {
    let mut label = String::new();
    for c in name.chars() {
        let c = c.to_ascii_lowercase();
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            label.push(c);
        } else if !label.is_empty() && !label.ends_with('-') {
            label.push('-');
        }
    }
    label.truncate(63);
    while label.ends_with('-') {
        label.pop();
    }
    if label.is_empty() {
        "workspace".into()
    } else {
        label
    }
}

pub(crate) fn scripts(
    definition: &Resolved,
    env: &BTreeMap<String, String>,
    editor: impl FnOnce() -> Result<String>,
) -> Result<BTreeMap<String, String>> {
    ensure!(
        definition.plan.remote_user == "1000" && definition.plan.workspace_folder == "/workspace",
        "unsupported workspace identity/path"
    );
    // The editor's root lines (kai's part), checked where the commit was.
    let editor = editor()?;
    let mut environment = String::from("# Frozen literal guest environment.\n");
    for (key, value) in env {
        ensure!(
            !key.is_empty()
                && key.bytes().enumerate().all(|(i, b)| b == b'_'
                    || b.is_ascii_alphabetic()
                    || (i > 0 && b.is_ascii_digit()))
                && !value.contains('\0'),
            "unsupported image/environment variable"
        );
        environment.push_str(&format!("export {key}={}\n", quote(value)));
    }
    // This session's variables (`room::prepare::session`), last.
    environment.push_str("if [ -r /job/session-env.sh ]; then . /job/session-env.sh; fi\n");
    let mut setup = String::from(
        "#!/bin/sh\nset -eu\n. /job/user-env.sh\ncd /workspace\nif [ \"$1\" = first ]; then\n",
    );
    setup.push_str("  :\n");
    for c in &definition.plan.post_create_commands {
        setup.push_str(&format!("  {}\n", command(c)));
    }
    setup.push_str("fi\n");
    for c in &definition.plan.post_start_commands {
        setup.push_str(&format!("{}\n", command(c)));
    }
    let marker = format!("/var/lib/kai/environment-{}", definition.source_revision);
    ensure!(
        definition.source_revision.len() == 64
            && definition
                .source_revision
                .bytes()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
        "invalid source revision"
    );
    let host = host_name(&definition.plan.name);
    let bootstrap = format!(
        r#"#!/bin/sh
set -eu
# The copy's host name, for prompts: sethostname through the image's
# hostname (the guest kernel has no /proc/sys); an image without one keeps
# the kernel's.
hostname {host} 2>/dev/null || {{ echo {host} > /proc/sys/kernel/hostname; }} 2>/dev/null || echo host_name_unset >&2
# The job inputs are root-owned before any unprivileged command starts.
chmod 600 /job/host-key
mkdir -p /run/sshd /var/lib/kai /home/1000
chown 0:0 /run/sshd /var/lib/kai
chmod 755 /run/sshd
chmod 700 /var/lib/kai
chown 1000:1000 /home/1000
chmod 700 /home/1000
# Keep image accounts except the two identities managed by this bootstrap.
awk -F: '$1 != "kai" && $1 != "sshd" && $3 != 1000 && $3 != 65532' /etc/passwd > /tmp/kai-passwd
printf '%s\n' 'kai:x:1000:1000:Workspace:/home/1000:/job/login.sh' 'sshd:x:65532:65532:sshd:/run/sshd:/bin/false' >> /tmp/kai-passwd
mv /tmp/kai-passwd /etc/passwd
awk -F: '$1 != "kai" && $1 != "sshd" && $3 != 1000 && $3 != 65532' /etc/group > /tmp/kai-group
printf '%s\n' 'kai:x:1000:' 'sshd:x:65532:' >> /tmp/kai-group
mv /tmp/kai-group /etc/group
if [ -f /etc/shadow ]; then
  awk -F: '$1 != "kai" && $1 != "sshd"' /etc/shadow > /tmp/kai-shadow
else
  : > /tmp/kai-shadow
fi
printf '%s\n' 'kai:*:1:0:99999:7:::' 'sshd:!:1:0:99999:7:::' >> /tmp/kai-shadow
chmod 600 /tmp/kai-shadow
mv /tmp/kai-shadow /etc/shadow
{editor}mode=start
if [ ! -f {marker} ]; then mode=first; fi
if ! /usr/bin/timeout --signal=TERM --kill-after=2 300 /usr/bin/setpriv --reuid=1000 --regid=1000 --clear-groups /bin/sh /job/setup.sh "$mode"; then
  echo setup_failed >&2
  exit 70
fi
: > {marker}
chmod 600 {marker}
exec /usr/sbin/sshd -D -e -f /job/sshd_config
"#
    );
    let sshd = "Port 2222\nListenAddress 127.0.0.1\nHostKey /job/host-key\nPidFile /tmp/sshd.pid\nAuthorizedKeysFile /job/client-key.pub\nStrictModes yes\nUsePAM no\nPermitRootLogin no\nPasswordAuthentication no\nKbdInteractiveAuthentication no\nAuthenticationMethods publickey\nAllowUsers kai\nAllowAgentForwarding no\nX11Forwarding no\nPermitTunnel no\nGatewayPorts no\nAllowTcpForwarding local\nPermitOpen 127.0.0.1:* localhost:*\nAllowStreamLocalForwarding local\nPermitUserEnvironment no\nPermitUserRC no\nMaxSessions 16\nMaxStartups 16\nSubsystem sftp internal-sftp\nLogLevel ERROR\n";
    Ok([
        ("bootstrap.sh".into(), bootstrap),
        ("setup.sh".into(), setup),
        (
            "login.sh".into(),
            "#!/bin/sh\n. /job/user-env.sh\nexec /bin/bash --noprofile --rcfile /job/bashrc.sh \"$@\"\n".into(),
        ),
        ("bashrc.sh".into(), "# Preserve user aliases, then apply the frozen environment.\nif [ -r /etc/bash.bashrc ]; then . /etc/bash.bashrc; fi\nif [ -r \"$HOME/.bashrc\" ]; then . \"$HOME/.bashrc\"; fi\n. /job/user-env.sh\n".into()),
        ("user-env.sh".into(), environment),
        ("sshd_config".into(), sshd.into()),
    ]
    .into())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn login_and_interactive_shells_keep_the_frozen_image_path() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let bin = temp.path().join("image-bin");
        std::fs::create_dir(&bin).unwrap();
        std::fs::write(bin.join("fixture-tool"), "#!/bin/sh\nprintf image-tool\n").unwrap();
        std::fs::set_permissions(
            bin.join("fixture-tool"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        let resolved = Resolved {
            format: "kai-environment-resolved/1".into(),
            support_profile: "kai-devcontainer/1".into(),
            reference: "project:.devcontainer/devcontainer.json".into(),
            source_revision: "a".repeat(64),
            sources: vec![],
            plan: room::definition::Plan::default(),
        };
        let env = BTreeMap::from([
            ("PATH".into(), format!("{}:/usr/bin:/bin", bin.display())),
            ("HOME".into(), temp.path().to_string_lossy().into()),
        ]);
        let rendered = scripts(&resolved, &env, || Ok(String::new())).unwrap();
        for name in ["login.sh", "bashrc.sh", "user-env.sh"] {
            std::fs::write(
                temp.path().join(name),
                rendered[name].replace("/job", &temp.path().to_string_lossy()),
            )
            .unwrap();
        }
        for mode in ["-c", "-ic", "-ilc"] {
            let run = || {
                std::process::Command::new("/bin/sh")
                    .arg(temp.path().join("login.sh"))
                    .args([mode, "fixture-tool"])
                    .env_clear()
                    .output()
                    .unwrap()
            };
            // The tool was just written: a child another test thread forks
            // meanwhile holds a copy of its writable descriptor until its
            // exec, and running the tool then fails with "Text file busy".
            let mut out = run();
            for _ in 0..20 {
                if !String::from_utf8_lossy(&out.stderr).contains("Text file busy") {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
                out = run();
            }
            assert!(
                out.status.success(),
                "{mode}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert_eq!(out.stdout, b"image-tool", "{mode}");
        }
    }

    #[test]
    fn a_host_name_is_a_dns_label() {
        for (name, label) in [
            ("Project", "project"),
            ("My Project (Local)", "my-project-local"),
            ("  --Rust_2024--  ", "rust-2024"),
            ("Café über", "caf-ber"),
            ("", "workspace"),
            ("ÄÖÜ", "workspace"),
        ] {
            assert_eq!(host_name(name), label, "{name:?}");
        }
        let long = host_name(&format!("{}-x", "a".repeat(62)));
        assert_eq!(long, "a".repeat(62));
    }

    #[test]
    fn literal_shell_values_do_not_expand_into_commands() {
        let temp = tempfile::tempdir().unwrap();
        let marker = temp.path().join("unexpected");
        let value = format!(
            "a'$(touch {})\n`touch {}`",
            marker.display(),
            marker.display()
        );
        let out = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(format!("printf '%s' {}", quote(&value)))
            .output()
            .unwrap();
        assert_eq!(String::from_utf8(out.stdout).unwrap(), value);
        assert!(!marker.exists());
    }
}
