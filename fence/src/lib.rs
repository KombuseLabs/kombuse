//! fence: a box for any agent.
//!
//! `fence run -- COMMAND` runs a command, usually a coding agent, in a box
//! built from a policy: the machine read-only, the home directory empty,
//! the working directory writable, no network except through fence's own
//! proxy to the hosts the policy names. Landlock and a syscall filter sit on
//! top. README.md is the contract; the module docs say how each part works.
//!
//! - [`policy`]: the policy file format, merging and variables.
//! - [`mounts`]: the box's file system, built by bubblewrap.
//! - [`mod@env`]: which variables reach the command.
//! - [`net`]: host rules; [`proxy`]: the proxy that enforces them.
//! - [`seccomp`], [`landlock`]: the two kernel layers inside the box.
//! - [`enter`]: the stage that runs inside the box before the command.
//! - [`km`]: running in `--km` wrapper mode.
//! - [`ledger`]: what fence records; [`learn`]: learn mode and `propose`.
//! - [`run`]: putting it together.
//! - [`commands`]: `fence proxy` and `fence propose`, which need no box.
//!
//! The box is Linux only. On macOS the crate builds what needs no box:
//! the policy, host rules, the proxy, the ledger, learn mode's proposal and
//! the two commands that use them, so that `fence proxy` can stand behind
//! a microVM's egress there too.

pub mod commands;
#[cfg(target_os = "linux")]
pub mod enter;
pub mod env;
pub mod fdpass;
#[cfg(target_os = "linux")]
pub mod km;
#[cfg(target_os = "linux")]
pub mod landlock;
pub mod learn;
pub mod ledger;
#[cfg(target_os = "linux")]
pub mod mounts;
pub mod net;
pub mod policy;
pub mod proxy;
#[cfg(target_os = "linux")]
pub mod run;
pub mod seccomp;
