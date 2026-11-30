//! One command in a fresh microVM, on Firecracker or libkrun: on Linux on
//! x86_64 with KVM on either, and on macOS on Apple Silicon on libkrun,
//! without an egress yet.
//!
//! This crate is the interface every backend implements and the pieces
//! they share; the backends and the rest are modules behind features:
//! `firecracker`, `libkrun`, `backends` (either, chosen at run time),
//! `drive`, `egress`, `image` and `workspace`. None is on by default. The
//! guest init is the package `kombuse-microvm-guest`, the libkrun worker
//! `kombuse-microvm-krun-worker`. The README says what a run needs on the
//! host. The principles every backend keeps:
//!
//! - **Pinned inputs.** Every file a run boots or loads (the VMM, the
//!   kernel, the guest init, a runtime) is named by its path and SHA-256 and
//!   refused when it does not match.
//! - **A tree in and out.** A directory is frozen before the run, given to
//!   the guest, and what the command left of it is handed back.
//! - **One strategy, chosen explicitly.** A caller names the backend. A
//!   backend says what it can do before anything starts, and a run that
//!   needs more is refused with the missing need named. Nothing falls back
//!   to another backend.
//! - **Unknown is not zero.** A value the run did not record, such as the
//!   exit status of a command that never ended, stays absent.
//!
//! What this crate holds:
//!
//! - [`Artifact`]: a pinned file, checked and frozen into a run's own copy.
//! - [`tree`]: a directory identified by its digest and frozen, never
//!   followed through a link.
//! - [`file`](mod@file): single files read with a bound and written once.
//! - [`RunDir`]: a run's own directory.
//! - [`hash`]: SHA-256 as lower-case hex.
//! - [`doctor`]: what running a VM needs on this machine, checked.
//! - [`e2fsprogs`]: the programs a run's drives are made and read with,
//!   pinned or from `PATH`.
//! - [`initramfs`]: the `newc` archive a backend boots its init from.
//! - [`Error`]: what went wrong on the host.
//! - [`control`]: a running Firecracker VM's API: its state, pause and
//!   resume, its balloon.
//! - [`machines`]: the notices of the machines that run now
//!   (`microvm-machine/1`), and [`monitor`]: how loaded the host and each
//!   of them is.
//! - [`spec`]: what to run (`microvm-spec/1`), and [`result`]: how it went
//!   (`microvm-result/1`), the same for every backend.
//! - [`backend`]: the strategy a backend implements ([`backend::Backend`]),
//!   what it can do ([`backend::Capabilities`]), and [`backend::prepare`],
//!   which refuses what it cannot before anything is made.
//! - With the feature `fake`, `fake`: a backend that boots nothing, for
//!   tests. With `conformance`, `conformance`: the checks every backend
//!   must pass.
//! - Behind their features: `firecracker`, `libkrun`, `backends`, `drive`,
//!   `egress`, `image`, `workspace`.

// The modules behind features name the core as `microvm::`, as every
// program that uses them does.
extern crate self as microvm;

mod artifact;
pub mod backend;
#[cfg(feature = "backends")]
pub mod backends;
#[cfg(any(test, feature = "conformance"))]
pub mod conformance;
#[cfg(unix)]
pub mod control;
pub mod doctor;
#[cfg(feature = "drive")]
pub mod drive;
pub mod e2fsprogs;
#[cfg(feature = "egress")]
pub mod egress;
mod error;
#[cfg(any(test, feature = "fake"))]
pub mod fake;
pub mod file;
#[cfg(feature = "firecracker")]
pub mod firecracker;
pub mod hash;
#[cfg(feature = "image")]
pub mod image;
pub mod initramfs;
#[cfg(feature = "libkrun")]
pub mod libkrun;
pub mod machines;
pub mod monitor;
pub mod result;
mod run_dir;
pub mod socket;
pub mod spec;
pub mod tree;
#[cfg(feature = "workspace")]
pub mod workspace;

pub use artifact::Artifact;
pub use error::{Error, Result};
pub use result::RunResult;
pub use run_dir::RunDir;
pub use spec::Spec;
pub use tree::{TreeRecord, TreeSource};
