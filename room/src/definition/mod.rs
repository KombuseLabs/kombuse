//! File-defined environments, independent of VM preparation and execution.
//!
//! [`Resolver`] discovers explicitly scoped files and resolves the supported
//! `devcontainer.json` subset into a frozen text snapshot and deterministic
//! plan. Reading a definition never downloads an image, executes a hook or
//! starts a workspace. See `room/contracts/room-devcontainer-1.md` for the
//! support profile and JSON records.
//!
//! The record names, the composition namespace in `customizations`, the
//! global directory and the source revision's domain separator keep the
//! values of the first program that wrote them, so existing definitions,
//! catalog texts and prepared copies stay valid. The contract lists them; a
//! later step adds neutral names that readers accept beside these.

pub mod builtin;
mod choose;
mod fs;
mod hash;
mod jsonc;
mod resolver;
mod validate;
pub mod wire;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;

pub use choose::{
    Choice, FALLBACK, Stack, StackDetection, Why, choose, choose_auto, choose_for_project,
    detect_stack, stack_fallback,
};
pub use resolver::Resolver;

/// Maximum size of one definition in bytes.
pub const MAX_FILE_BYTES: usize = 64 * 1024;
/// Maximum aggregate source bytes per resolution.
pub const MAX_TOTAL_BYTES: usize = 1024 * 1024;
/// Maximum number of distinct source files per resolution.
pub const MAX_FILES: usize = 32;
/// Maximum number of reference edges in a path.
pub const MAX_DEPTH: usize = 16;

/// Explicit roots; a library caller never inherits process environment implicitly.
#[derive(Clone, Debug)]
pub struct Roots {
    /// Selected project root. Discovery never walks to a parent project.
    pub project: PathBuf,
    /// Directory containing global `<id>/devcontainer.json` definitions.
    pub global: Option<PathBuf>,
    /// Installed resource directory containing built-in definitions, if supplied.
    pub builtin: Option<PathBuf>,
}

impl Roots {
    /// Global root from explicit XDG/HOME values. Relative XDG values are ignored
    /// as required by XDG; a missing absolute home leaves global scope absent.
    pub fn global_directory(
        xdg: Option<&std::path::Path>,
        home: Option<&std::path::Path>,
    ) -> Option<PathBuf> {
        xdg.filter(|p| p.is_absolute())
            .map(|p| p.join("kai/environments"))
            .or_else(|| {
                home.filter(|p| p.is_absolute())
                    .map(|p| p.join(".config/kai/environments"))
            })
    }
}

/// A source-aware failure, suitable for keeping an invalid catalog row visible.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct Diagnostic {
    /// Stable machine-readable error code.
    pub code: &'static str,
    /// Scoped source identity or root identifier.
    pub source: String,
    /// Explanation without source text or environment values.
    pub message: String,
    /// Reference chain, including the failing destination when known.
    pub chain: Vec<String>,
    /// One-based source line for syntax failures.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
    /// One-based byte column for syntax failures.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub column: Option<usize>,
}
impl Diagnostic {
    pub(crate) fn new(code: &'static str, source: &str, message: impl Into<String>) -> Self {
        Self {
            code,
            source: source.into(),
            message: message.into(),
            chain: vec![],
            line: None,
            column: None,
        }
    }
}
impl fmt::Display for Diagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}: {}", self.source, self.code, self.message)?;
        if let (Some(line), Some(column)) = (self.line, self.column) {
            write!(f, " at {line}:{column}")?;
        }
        if !self.chain.is_empty() {
            write!(f, " [{}]", self.chain.join(" -> "))?;
        }
        Ok(())
    }
}
impl std::error::Error for Diagnostic {}

/// A guest-only command; argv arrays represent one direct execution.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum Command {
    /// Execute through `/bin/sh -c` inside the guest.
    Shell(String),
    /// Execute the first element with the remaining arguments, without a shell.
    Argv(Vec<String>),
}

/// Execution fields with defaults applied only after all parents were merged.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Plan {
    /// Display name, never an identity.
    pub name: String,
    /// Digest-pinned OCI image reference; not downloaded by the resolver.
    pub image: String,
    /// Fixed guest project location.
    pub workspace_folder: String,
    /// Guest UID/GID used by setup and IDE descendants.
    pub remote_user: String,
    /// Literal environment variables; no host expansion.
    pub container_env: BTreeMap<String, String>,
    /// Stable union of guest loopback ports.
    pub forward_ports: Vec<u16>,
    /// Ordered first-creation commands.
    pub post_create_commands: Vec<Command>,
    /// Ordered per-start commands.
    pub post_start_commands: Vec<Command>,
    /// Tool namespaces retained for inspection but not executed by the runtime.
    pub unapplied_customizations: BTreeMap<String, Value>,
    /// Fixed profile setting, no host user probe.
    pub user_env_probe: String,
    /// Fixed profile setting, no automatic UID changes.
    pub update_remote_user_uid: bool,
    /// Fixed profile setting; closing the IDE does not stop the workspace.
    pub shutdown_action: String,
    /// The runtime owns the entry command.
    pub override_command: bool,
    /// Declared lifecycle setting (readiness also waits for postStart).
    pub wait_for: String,
}
impl Default for Plan {
    fn default() -> Self {
        Self {
            name: String::new(),
            image: String::new(),
            workspace_folder: "/workspace".into(),
            remote_user: "1000".into(),
            container_env: BTreeMap::new(),
            forward_ports: vec![],
            post_create_commands: vec![],
            post_start_commands: vec![],
            unapplied_customizations: BTreeMap::new(),
            user_env_probe: "none".into(),
            update_remote_user_uid: false,
            shutdown_action: "none".into(),
            override_command: true,
            wait_for: "postCreateCommand".into(),
        }
    }
}

/// One exact source snapshot in application order (parents before child).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Source {
    /// Scoped identity, canonical within its declared root.
    pub identity: String,
    /// Original UTF-8 JSONC, including comments and trailing whitespace.
    pub text: String,
}

/// An inspected definition. This is not a runtime-readiness receipt.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Resolved {
    /// Record version, `kai-environment-resolved/1`.
    pub format: String,
    /// Supported field semantics, `kai-devcontainer/1`.
    pub support_profile: String,
    /// Explicit scoped entry reference supplied by the caller.
    pub reference: String,
    /// SHA-256 of length-prefixed ordered identities and exact text bytes.
    pub source_revision: String,
    /// Captured source closure; dispatch can use these bytes without rereading.
    pub sources: Vec<Source>,
    /// Effective execution fields.
    pub plan: Plan,
}

/// File validity; runtime readiness belongs to the later preparation adapter.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// File closure is supported and valid; no runtime readiness is asserted.
    Valid,
    /// Invalid input, I/O or composition failure.
    Invalid,
    /// A field or value is outside the supported profile.
    Unsupported,
}

/// One discovered definition, including failures instead of hiding the row.
#[derive(Clone, Debug, Serialize)]
pub struct Entry {
    /// Explicit scoped reference for inspect.
    pub reference: String,
    /// `project`, `global` or `builtin`.
    pub scope: String,
    /// Effective display name or the reference when resolution failed.
    pub name: String,
    /// Definition validity only.
    pub status: Status,
    /// Revision only when the complete closure was resolved.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_revision: Option<String>,
    /// Actionable error when invalid/unsupported.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<Diagnostic>,
}

/// Deterministically ordered discovery result. Root failures do not hide other scopes.
#[derive(Clone, Debug, Serialize)]
pub struct Catalog {
    /// Record version, `kai-environment-list/1`.
    pub format: String,
    /// Project entries first, then global, then built-in; sorted within each scope.
    pub entries: Vec<Entry>,
    /// Missing optional roots are empty; unreadable/invalid roots are reported here.
    pub diagnostics: Vec<Diagnostic>,
}

/// Portable text export receipt; never includes VM state, credentials or project sources.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExportReceipt {
    /// Record version, `kai-environment-export/1`.
    pub format: String,
    /// Original scoped entry reference.
    pub reference: String,
    /// Source revision of the original closure.
    pub source_revision: String,
    /// Source revision of the exported relative-only closure.
    pub exported_revision: String,
    /// Destination directory containing `devcontainer.json` and any `layers/`.
    pub output: PathBuf,
    /// Exported relative file paths in deterministic resolution order.
    pub files: Vec<String>,
}
