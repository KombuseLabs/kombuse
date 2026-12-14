//! Preparing an environment and running it as a persistent workspace.
//!
//! [`prepare`] freezes a resolved definition, a project import, a built image
//! and the inputs of an SSH access session into a prepared directory, without
//! starting anything. The lifecycle functions then start, stop, reconcile and
//! capture it on `microvm::workspace`, every session a fresh VM.
//!
//! What a caller adds on top of the access session (an editor, for example)
//! comes through [`Caller`]: its own checks, guest files, layers and the
//! commands that own a session and relay a connection. Record names and the
//! guest's user and paths keep the values of kai, where this code started.

mod access;
mod access_runtime;
mod bootstrap;
#[cfg(test)]
mod compat;
pub mod layer;
mod lifecycle;
mod make;
pub mod pins;
pub mod relayer;
pub mod session;
#[cfg(test)]
mod standin;
#[cfg(test)]
mod upgrade;
pub use access::{Connection, connection, shell};
pub use access_runtime::AccessRuntime;
pub use lifecycle::*;
pub use make::{checked, pin, prepare, prepare_with_origins, write};
pub use microvm::workspace::Request;
pub use pins::{Pin, pins};
pub use relayer::relayer;
pub use session::Session;

use microvm::{Artifact, spec::GuestFile};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::future::Future;
use std::path::{Path, PathBuf};

/// Explicit local machine and access inputs; never derived from a text layer.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Config {
    /// Concrete backend and pinned kernel/init/worker setup.
    pub runtime: microvm::workspace::Runtime,
    /// Local machine resources.
    pub machine: microvm::spec::Machine,
    /// Maximum session lifetime; separate from the five-minute startup limit.
    pub session_ms: u64,
    /// Pinned OpenSSH client.
    pub ssh: Artifact,
    /// Pinned ssh-keygen for fresh workspace-scoped identities.
    pub keygen: Artifact,
    /// Locally granted setup/session egress, independent of definition text.
    #[serde(default)]
    pub ways_out: microvm::spec::WaysOut,
    /// The caller's own inputs, kept beside these in the prepared record. The
    /// caller checks them ([`Caller`]); unknown names are its to refuse.
    #[serde(flatten)]
    pub caller: serde_json::Map<String, serde_json::Value>,
}

/// Immutable environment preparation record; workspace state lives separately.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Prepared {
    /// `kai-environment-prepared/1`.
    pub format: String,
    /// Exact texts and effective execution plan at creation.
    pub definition: room::definition::Resolved,
    /// Original project root used for change reporting, never a live mount.
    pub project: PathBuf,
    /// Where the project came from when it is a single-repository clone
    /// (`room::clone`); its `.git` is then imported and checked in with the
    /// project.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<room::import::Origin>,
    /// Where the project's repositories came from when it is a multi-repository
    /// (or subdirectory) clone (`room::clone`); each repository's `.git` is
    /// imported and checked in with the project.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub origins: Vec<room::import::Origin>,
    /// Frozen creation input consumed by the generic workspace crate.
    pub creation: microvm::workspace::Creation,
    /// Explicit machine, access and caller inputs.
    pub config: Config,
    /// Environment visible to setup and access descendants, including image defaults.
    pub guest_env: BTreeMap<String, String>,
}

/// One argument of a caller's command: a path (quoted for a shell where a
/// shell reads it) or a fixed word (letters, digits, `-`).
#[derive(Clone, Debug)]
pub enum Arg {
    /// A path argument.
    Path(PathBuf),
    /// A fixed word.
    Word(&'static str),
}

/// What a caller adds to an environment's preparation and how its commands
/// are run. Preparation calls these in a fixed order: [`Caller::check`]
/// before anything is made, then [`Caller::files`], [`Caller::guest_path`],
/// [`Caller::bootstrap`], [`Caller::access_files`] and [`Caller::layers`].
pub trait Caller {
    /// Check the caller's own inputs; nothing exists yet.
    fn check(&self) -> impl Future<Output = anyhow::Result<()>>;
    /// Names of empty private files the caller's commands expect in the
    /// prepared directory.
    fn files(&self) -> &[&'static str];
    /// Adjust the guest environment (for example a PATH entry).
    fn guest_path(&self, env: &mut BTreeMap<String, String>);
    /// Root bootstrap lines that run before setup.
    fn bootstrap(&self) -> anyhow::Result<String>;
    /// The pinned guest files of the access runtime (shell tools, sshd and
    /// the libraries they need).
    fn access_files(&self) -> anyhow::Result<Vec<GuestFile>>;
    /// The caller's own layers, built into `directory`, above the access layer.
    fn layers(&self, directory: &Path) -> impl Future<Output = anyhow::Result<Vec<Artifact>>>;
}

/// The program that owns sessions and relays connections, with the leading
/// arguments for an action (`own` or `connect`) in a prepared `directory`.
pub trait Commands {
    /// The program.
    fn program(&self) -> &Path;
    /// The arguments before the directory and the action's own arguments.
    fn prefix(&self, directory: &Path, action: &'static str) -> Vec<Arg>;
}
