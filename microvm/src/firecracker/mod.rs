//! microvm's Firecracker backend.
//!
//! [`Firecracker`] boots a `microvm-spec/1` with a [`Launch`]: the pinned
//! Firecracker and kernel ([`DOWNLOADS`], fetched into a cache and checked
//! by [`fetch()`]) and the initramfs with the guest init. [`doctor`] says
//! what a run on it needs on this machine.
//!
//! A run, step by step:
//!
//! 1. The spec is checked against [`Firecracker`]'s capabilities (by
//!    `microvm::backend::prepare`), the image and the layers against their
//!    pins, and the run directory is made.
//! 2. The job drive, an ext4 file, is built with `mke2fs -d` from
//!    `job.json`, the frozen tree and the guest files under `/job/`. With a
//!    kept upper layer, an empty ext4 file is made beside its target.
//! 3. `vm.json` is written and Firecracker started on it (`--config-file`,
//!    and its API on `api.sock` in the run's directory for
//!    [`microvm::control`]: state, pause, the balloon), in its own process
//!    group, with the serial console going to `console.log`. The drives:
//!    the image, the job drive, the layers read-only, the upper drive; a
//!    balloon, empty at start, through which the guest reports its memory.
//! 4. The guest init runs the command and resets the VM, which ends
//!    Firecracker. A VM that has not ended [`GRACE`] after the time limit
//!    is killed, and `e2fsck -fy` then repairs the job drive; a cancelled
//!    run is killed at once.
//! 5. `out/` is read back from the job drive with `debugfs`, which never
//!    mounts it; with a tree out, the tree too, into `out/tree`. The upper
//!    drive is kept, renamed into place, only when the command exited with
//!    0. Neither a layer nor an upper drive is ever mounted on the host.
//! 6. `result.json` is written, last and once.
//!
//! - **Pinned.** Each download is named by its URL and SHA-256, and the
//!   file kept from it by its own. A file that does not match is refused
//!   and leaves nothing behind.
//! - **Downloads only when asked.** Nothing here fetches on its own;
//!   [`fetch()`] is what a person's command calls.
//! - **Async** where it waits on the network; the caller runs the runtime.
//! - **Linux only**, on x86_64 with `/dev/kvm`. Elsewhere the module
//!   compiles, so that a build with `backends` serves libkrun, but
//!   [`Launch::from_cache`] refuses: no Firecracker VM starts.

mod backend;
pub mod doctor;
mod fetch;
mod launch;
mod pins;
mod run;
mod ways_in;
mod ways_out;

pub use backend::Firecracker;
pub use fetch::{Fetched, fetch};
pub use launch::Launch;
pub use pins::{DOWNLOADS, Download, FIRECRACKER, KERNEL};
pub use run::{FirecrackerRun, GRACE};
