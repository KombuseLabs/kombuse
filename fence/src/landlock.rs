//! Landlock inside the box: a second wall behind bubblewrap's mounts,
//! enforced by the kernel on every path the command opens.
//!
//! The command may read and execute everything it can see, and write only
//! below the writable paths: `files.write`, the scratch directories, `/tmp`,
//! and `/dev` and `/proc` (terminals, `/dev/null`, `/proc/self`). It may not
//! signal processes outside its Landlock domain or connect to abstract
//! UNIX sockets outside it.
//!
//! fence asks for Landlock ABI 9 (Linux 7.1), which also governs connecting
//! to pathname UNIX sockets: there only sockets below the writable paths can
//! be reached. On older kernels the rights a kernel does not know are left
//! out (best effort) and the start record says how much was enforced; the
//! sockets of the machine are then hidden by bubblewrap alone
//! (`box.hide_sockets`).

use std::path::PathBuf;

use landlock::{
    ABI, Access, AccessFs, CompatLevel, Compatible, RulesetAttr, RulesetCreatedAttr, RulesetStatus,
    Scope, path_beneath_rules,
};

/// How far Landlock holds: `full`, `partial` or `none`, and the kernel's
/// Landlock ABI (0 without Landlock).
#[derive(Clone, Debug)]
pub struct Status {
    pub enforced: &'static str,
    pub abi: u32,
}

/// The Landlock ABI of the running kernel; 0 without Landlock.
pub fn kernel_abi() -> u32 {
    const LANDLOCK_CREATE_RULESET_VERSION: libc::c_uint = 1;
    // SAFETY: the version query takes no ruleset attributes.
    let v = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            std::ptr::null::<u8>(),
            0usize,
            LANDLOCK_CREATE_RULESET_VERSION,
        )
    };
    if v < 0 { 0 } else { v as u32 }
}

/// Restricts the calling thread and everything it executes.
pub fn restrict(writable: &[PathBuf]) -> Result<Status, String> {
    let abi = ABI::V9;
    let e = |e: landlock::RulesetError| format!("landlock: {e}");
    let status = landlock::Ruleset::default()
        .set_compatibility(CompatLevel::BestEffort)
        .handle_access(AccessFs::from_all(abi))
        .map_err(e)?
        .scope(Scope::from_all(abi))
        .map_err(e)?
        .create()
        .map_err(e)?
        .add_rules(path_beneath_rules(["/"], AccessFs::from_read(abi)))
        .map_err(e)?
        .add_rules(path_beneath_rules(writable, AccessFs::from_all(abi)))
        .map_err(e)?
        .restrict_self()
        .map_err(e)?;
    let enforced = match status.ruleset {
        RulesetStatus::FullyEnforced => "full",
        RulesetStatus::PartiallyEnforced => "partial",
        RulesetStatus::NotEnforced => "none",
    };
    Ok(Status {
        enforced,
        abi: kernel_abi(),
    })
}
