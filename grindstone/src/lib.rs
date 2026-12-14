//! Claude Code session transcripts and Codex rollouts to session metrics.
//!
//! The library derives fact rows from transcript bytes the caller already
//! holds ([`derive_session`], [`derive_codex_session`]) and turns them into
//! Arrow record batches ([`session_batches`]). It never reads or writes files,
//! except in the opt-in `fs` module.
//! [`layout::group`] tells which files below a transcript root make up one
//! session; the `zstd` feature lets every entry point take zstd-compressed
//! bytes ([`compression`]). The `fs` feature reads a whole root from disk into
//! sessions in memory, named as `scan` names them (`fs::derive_dir`).
//!
//! Transcript formats change with the CLI releases that write them. Each
//! format version has its own adapter ([`adapters`]), picked by the CLI
//! version a transcript declares; a [`format::FormatCheck`] reports where a
//! transcript differs from what its adapter was verified on, as diagnostics
//! with a severity ([`diagnostics`]).
//!
//! The `grindstone` binary is a crate of its own (`grindstone-cli`, in
//! `cli/` beside this one): transcript discovery under a Claude or Codex
//! home, incremental Parquet datasets with a manifest, and integrity checks.
//! This crate has no default features and none of the binary's
//! dependencies; `features = ["zstd"]` reads compressed transcripts.
//!
//! [`arrow`] is re-exported so consumers name the exact arrow version the
//! batches are built with.

pub use arrow;

pub mod adapters;
pub mod compression;
pub mod diagnostics;
pub mod format;
pub mod glob;
pub mod layout;
pub mod model;
pub mod reads;
pub mod session;
pub mod tables;
pub mod util;

#[cfg(feature = "fs")]
pub mod fs;

pub use adapters::{
    derive_antigravity_session, derive_codex_session, derive_kai_session, derive_session, Agent,
    AntigravityInput, CodexInput, KaiInput,
};
pub use session::{SessionInput, SessionOutput, Subagent, SubagentInput, TranscriptFile};
pub use tables::{session_batches, SessionBatches};

#[cfg(feature = "event-parquet")]
pub mod event_parquet;
