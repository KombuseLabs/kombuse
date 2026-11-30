//! Persistent, backend-neutral microVM workspaces.
//!
//! Immutable states are published with a single durable snapshot binding the
//! head, revision, generation and replay receipts. See `microvm-workspace/1`.

mod owner;
mod store;

use std::collections::BTreeMap;
use std::path::PathBuf;

use anyhow::{Result, ensure};
use microvm::spec::{Command, Home, Root, RunKind, Spec};
use microvm::{Artifact, TreeSource};
use serde::{Deserialize, Serialize};

pub use owner::{capture, create, own, own_session, stop};
pub use store::{delete, inspect, reconcile, relayer};

/// Inputs of one generation ([`own_session`]): what changes from session to
/// session, such as a route to a proxy on the host that has a new port each
/// time it starts. They are added to the profile's session spec and never
/// persisted in the snapshot.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Session {
    /// Ports out of the guest, beside the profile's.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ports: Vec<microvm::spec::Port>,
    /// Guest files under `/job/`, beside the profile's.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<microvm::spec::GuestFile>,
    /// This session's egress, in place of the profile's: what the caller
    /// grants at this start. None leaves the profile's as it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub egress: Option<microvm::spec::Egress>,
    /// Who started this session, for the machine's notice
    /// ([`microvm::machines`]), in place of the profile's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<microvm::spec::Owner>,
}

impl Session {
    /// Add these inputs to `spec`, refusing a guest port or path the spec
    /// already has; an egress takes the place of the spec's.
    pub fn apply(&self, spec: &mut Spec) -> Result<()> {
        if let Some(egress) = &self.egress {
            spec.ways_out.egress = Some(egress.clone());
        }
        if let Some(owner) = &self.owner {
            owner.validate()?;
            spec.owner = Some(owner.clone());
        }
        for port in &self.ports {
            ensure!(
                !spec.ways_out.ports.iter().any(|p| p.guest == port.guest)
                    && !spec.ways_in.iter().any(|p| p.guest == port.guest),
                "session port {} is the profile's already",
                port.guest
            );
            spec.ways_out.ports.push(port.clone());
        }
        for file in &self.files {
            ensure!(
                !spec.files.iter().any(|f| f.guest_path == file.guest_path),
                "session file {} is the profile's already",
                file.guest_path
            );
            spec.files.push(file.clone());
        }
        Ok(())
    }
}

/// Persisted workspace format.
pub const FORMAT: &str = "microvm-workspace/1";
/// Maximum retained request records. Exhaustion refuses new requests.
pub const MAX_RECEIPTS: usize = 4096;

/// Frozen runtime input, independent of environment source formats.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    /// Optional pinned runtime configuration for detached CLI owners.
    #[serde(default)]
    pub runtime: Option<Runtime>,
    /// Session spec without a state/output layer or incoming socket paths.
    pub session: Spec,
    /// Short initialization command used when importing the project.
    pub import: Command,
    /// Root path containing the project, usually `/workspace`.
    pub project_path: String,
    /// Guest export exclusions, in the tree contract's syntax.
    #[serde(default)]
    pub exclude: Vec<String>,
    /// Additional guest ports exposed on private per-generation Unix sockets.
    #[serde(default)]
    pub incoming_ports: Vec<u16>,
    /// Guest endpoint which proves setup has finished.
    pub readiness: Readiness,
    /// Bounded time for merge/import/capture runs.
    pub maintenance_ms: u64,
    /// How many of the session's layers, bottom first, are the base the
    /// state is kept against. The check-in merge reads the image and these
    /// only; the layers above them are given anew to every session (an
    /// editor's, a terminal's), so a whiteout over a file that only they
    /// hold is not kept, and the file is there again in the next session.
    /// Without it, every layer is the base. Fewer layers in the merge also
    /// keep it within a backend's block devices.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_layers: Option<usize>,
}

/// An application-level ready check over an incoming guest port.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Readiness {
    /// Guest loopback TCP port; automatically exposed on a private Unix socket.
    pub port: u16,
    /// Required bytes at the beginning of the server's response (for example SSH-2.0-).
    pub prefix: String,
    /// Startup deadline, including setup hooks, at most five minutes.
    pub timeout_ms: u64,
}

impl Profile {
    /// Validate before creating any workspace directory or running a VM.
    pub fn validate(&self) -> Result<()> {
        if let Some(runtime) = &self.runtime {
            microvm::backends::Setup::from_json(&serde_json::to_vec(&runtime.setup)?)?;
        }
        let s = &self.session;
        s.validate()?;
        ensure!(
            s.kind == RunKind::Command && s.tree.is_none() && s.ways_in.is_empty(),
            "profile requires a command without a tree or incoming host paths"
        );
        ensure!(
            matches!(&s.root, Root::Image { layers, keep_upper: None, .. } if layers.len() <= 6),
            "profile requires an image and at most six layers, without keep_upper"
        );
        ensure!(
            s.command.home == Home::Root,
            "workspace sessions require a persistent root home"
        );
        if let (Some(base), Root::Image { layers, .. }) = (self.base_layers, &s.root) {
            ensure!(
                base <= layers.len(),
                "base_layers is {base}, but the session has {} layers",
                layers.len()
            );
        }
        ensure!(
            self.maintenance_ms > 0 && self.maintenance_ms <= 300_000,
            "maintenance deadline must be 1..=300000 ms"
        );
        let r = &self.readiness;
        ensure!(
            r.port != 0
                && !r.prefix.is_empty()
                && r.prefix.len() <= 128
                && r.timeout_ms > 0
                && r.timeout_ms <= 300_000
                && r.timeout_ms <= s.command.timeout_ms,
            "invalid readiness port, prefix or deadline"
        );
        ensure!(
            !s.ways_out.ports.iter().any(|p| p.guest == r.port),
            "readiness port conflicts with an outgoing port"
        );
        let ports: std::collections::BTreeSet<_> = self.incoming_ports.iter().copied().collect();
        ensure!(
            ports.len() == self.incoming_ports.len()
                && ports.len() <= 15
                && !ports.contains(&0)
                && !ports.contains(&r.port),
            "invalid or duplicate incoming ports"
        );
        ensure!(
            !s.ways_out.ports.iter().any(|p| ports.contains(&p.guest)),
            "incoming/outgoing port conflict"
        );
        let mut check = s.clone();
        check.command = self.import.clone();
        check.tree = Some(microvm::spec::Tree {
            input: None,
            output: true,
            at: Some(self.project_path.clone()),
            exclude: self.exclude.clone(),
        });
        check.validate()?;
        Ok(())
    }
}

/// Lifecycle visible to callers. Errors are carried separately.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    /// No live session; head is the last successfully checked-in state.
    Stopped,
    /// VM preparation or guest setup is pending.
    Starting,
    /// Setup and the application endpoint have been verified.
    Ready,
    /// Clean shutdown or check-in is pending.
    Stopping,
    /// Deletion tombstone; replay records remain available.
    Deleted,
}

/// Mutating operation identity with optimistic concurrency.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    /// Caller-generated identifier, 1..=128 ASCII letters/digits/hyphen/underscore.
    pub id: String,
    /// Revision observed by the caller; replay is checked first.
    pub expected_revision: u64,
}
impl Request {
    pub(crate) fn validate(&self) -> Result<()> {
        ensure!(
            !self.id.is_empty()
                && self.id.len() <= 128
                && self
                    .id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
            "invalid request id"
        );
        Ok(())
    }
}

/// Stable answer stored in the same snapshot as the operation's effect.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Receipt {
    /// Original request.
    pub request: Request,
    /// Operation name.
    pub action: String,
    /// Revision at completion, unaffected by later requests.
    pub revision: u64,
    /// Session generation at completion.
    pub generation: u64,
    /// Phase at completion.
    pub phase: Phase,
    /// State digest at completion, absent if initial creation failed.
    pub head: Option<String>,
    /// Frozen project export for a successful capture.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tree: Option<TreeSource>,
    /// Failure reason; absence indicates completion without an error.
    pub error: Option<String>,
}

/// One authoritative snapshot; written atomically, never edited by callers.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Snapshot {
    /// [`FORMAT`].
    pub format: String,
    /// Digest of the original creation input, for exact creation replay.
    pub creation_sha256: String,
    /// Frozen profile.
    pub profile: Profile,
    /// Last committed immutable state; absent until import succeeds.
    pub head: Option<Artifact>,
    /// Monotonic snapshot revision.
    pub revision: u64,
    /// Monotonic session fencing token.
    pub generation: u64,
    /// Current lifecycle phase.
    pub phase: Phase,
    /// Latest runtime/storage error, if any.
    pub error: Option<String>,
    /// Completed operation results keyed by request id.
    pub receipts: BTreeMap<String, Receipt>,
    /// Operations durably admitted but not completed.
    pub pending: BTreeMap<String, Pending>,
}

/// Durable admission record for crash recovery.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Pending {
    /// Original request.
    pub request: Request,
    /// Operation name.
    pub action: String,
}

impl Snapshot {
    pub(crate) fn replay(&self, action: &str, request: &Request) -> Result<Option<Receipt>> {
        request.validate()?;
        if let Some(r) = self.receipts.get(&request.id) {
            ensure!(
                r.request == *request && r.action == action,
                "request id reused with different input"
            );
            return Ok(Some(r.clone()));
        }
        if let Some(p) = self.pending.get(&request.id) {
            ensure!(
                p.request == *request && p.action == action,
                "pending request id reused with different input"
            );
            anyhow::bail!("request is pending");
        }
        ensure!(
            self.revision == request.expected_revision,
            "revision conflict: expected {}, actual {}",
            request.expected_revision,
            self.revision
        );
        ensure!(
            self.receipts.len() + self.pending.len() < MAX_RECEIPTS,
            "request ledger is full"
        );
        Ok(None)
    }
    pub(crate) fn admit(&mut self, action: &str, request: &Request) {
        self.pending.insert(
            request.id.clone(),
            Pending {
                request: request.clone(),
                action: action.into(),
            },
        );
    }
    pub(crate) fn finish(&mut self, id: &str, error: Option<String>) -> Result<Receipt> {
        let p = self
            .pending
            .remove(id)
            .ok_or_else(|| anyhow::anyhow!("missing pending request"))?;
        let receipt = Receipt {
            request: p.request,
            action: p.action,
            revision: self.revision,
            generation: self.generation,
            phase: self.phase,
            head: self.head.as_ref().map(|h| h.sha256.clone()),
            error,
            tree: None,
        };
        self.receipts.insert(id.into(), receipt.clone());
        Ok(receipt)
    }
}

/// Frozen initial project input and profile.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Creation {
    /// Resolved profile, validated before import.
    pub profile: Profile,
    /// Project tree, already filtered/frozen by the consumer.
    pub tree: TreeSource,
}

/// Pinned concrete backend setup, frozen with the profile by a CLI consumer.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Runtime {
    /// Explicit backend selection.
    pub backend: microvm::backend::BackendId,
    /// Pinned runtime artifacts, never inferred from a running legacy service.
    pub setup: microvm::backends::Setup,
}

/// Private endpoint path for a session's ready service.
pub fn endpoint(directory: &std::path::Path, generation: u64) -> PathBuf {
    directory
        .join("sessions")
        .join(generation.to_string())
        .join("ide.sock")
}

#[cfg(test)]
mod tests;

/// Private socket of an additional declared guest service.
pub fn service_endpoint(directory: &std::path::Path, generation: u64, port: u16) -> PathBuf {
    directory
        .join("sessions")
        .join(generation.to_string())
        .join(format!("port-{port}.sock"))
}
