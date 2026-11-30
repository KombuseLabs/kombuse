//! The access runtime a room-hosted service gives every workspace: the pinned
//! guest files of the SSH access layer (shell tools, sshd and the libraries
//! they need), listed in a pinned file of its own (`room-access/1`).
use anyhow::{Context, Result, ensure};
use microvm::{Artifact, spec::GuestFile};
use serde::{Deserialize, Serialize};

/// `room-access/1`: the access layer's pinned guest files.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccessRuntime {
    /// `room-access/1`.
    pub format: String,
    /// Every file of the access layer, at its guest path.
    pub files: Vec<GuestFile>,
}

impl AccessRuntime {
    /// Read and check the pinned access runtime file; its `sshd` must be a
    /// program for this host's guests (`room::platform`).
    pub fn read(pin: &Artifact) -> Result<AccessRuntime> {
        let runtime: AccessRuntime = serde_json::from_slice(&pin.read(2 * 1024 * 1024)?)?;
        ensure!(
            runtime.format == "room-access/1",
            "unsupported access runtime"
        );
        let sshd = runtime
            .files
            .iter()
            .find(|f| f.guest_path == "/usr/sbin/sshd")
            .context("access runtime has no /usr/sbin/sshd")?;
        let guest = room::platform::Guest::host()
            .with_context(|| format!("no environments on {}", room::platform::host_name()))?;
        let mut header = [0u8; 20];
        std::fs::File::open(&sshd.artifact.path)
            .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut header))
            .with_context(|| format!("{}", sshd.artifact.path.display()))?;
        ensure!(
            room::platform::is_elf_for(&header, guest),
            "the access runtime's sshd is not a program for {} guests",
            guest.arch
        );
        Ok(runtime)
    }
}
