//! The machines that run now: every run posts a notice (`microvm-machine/1`,
//! `contracts/microvm-machine-1.md`) once its VMM has started and takes it
//! down when the VMM has ended, so that a program that did not start a VM
//! can list it, measure it ([`crate::monitor`]) and name its owner.
//!
//! The notices live in one directory per user, [`directory`]: the
//! environment's `MICROVM_MACHINES_DIR` when it is set, else
//! `$XDG_RUNTIME_DIR/microvm/machines`, else `microvm-<uid>/machines` in
//! the temporary directory. A notice is a diagnostic aid, not part of the
//! run: a run whose notice cannot be written runs as it would, and a
//! notice a killed process left behind is recognised by its process' start
//! time and removed by the next [`list`].
//!
//! ```
//! use microvm::machines;
//!
//! let dir = std::env::temp_dir().join(format!("machines-doc-{}", std::process::id()));
//! let _ = std::fs::remove_dir_all(&dir);
//! std::fs::create_dir_all(&dir).unwrap();
//! // Nothing posted: nothing runs.
//! assert!(machines::list(&dir).is_empty());
//! std::fs::remove_dir_all(&dir).unwrap();
//! ```

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::backend::BackendId;
use crate::file::{self, Links};
use crate::spec::{Machine, Owner, Spec};

/// The format a notice names.
pub const FORMAT: &str = "microvm-machine/1";

/// The variable that names the notices' directory in place of the default.
pub const DIR_ENV: &str = "MICROVM_MACHINES_DIR";

/// The most bytes of a notice read.
const MAX_NOTICE: usize = 64 * 1024;

/// One running machine, as its run posted it.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Notice {
    /// [`FORMAT`].
    pub format: String,
    /// The run's id: 16 hex digits of the SHA-256 of its directory's path,
    /// the notice's file name without `.json`.
    pub id: String,
    /// The backend that runs it.
    pub backend: BackendId,
    /// The VMM's process: Firecracker, or libkrun's worker.
    pub pid: u32,
    /// When that process started, in clock ticks after boot (Linux,
    /// `/proc/<pid>/stat`); absent where it is not known. A process of the
    /// same id that started at another time is another process.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid_start: Option<u64>,
    /// When the VMM started, in milliseconds since the Unix epoch.
    pub started_at_ms: u64,
    /// The processors and memory the VM was given.
    pub machine: Machine,
    /// The run's directory.
    pub dir: PathBuf,
    /// Processes of the host that serve this VM alone, such as its egress.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub helpers: Vec<Helper>,
    /// Who started the run, as its spec says; absent when it does not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<Owner>,
    /// The VMM's API socket, where it has one ([`crate::control`]):
    /// Firecracker's; absent for libkrun.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control: Option<PathBuf>,
}

/// A process that serves one VM.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Helper {
    /// What it does: `egress`.
    pub role: String,
    /// Its process.
    pub pid: u32,
    /// As [`Notice::pid_start`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid_start: Option<u64>,
}

impl Helper {
    /// The helper `role` running as `pid`, its start time read now.
    pub fn new(role: &str, pid: u32) -> Helper {
        Helper {
            role: role.into(),
            pid,
            pid_start: process_start(pid),
        }
    }
}

impl Notice {
    /// Whether its VMM still runs: the process is there and, where its
    /// start time was recorded, started then.
    pub fn alive(&self) -> bool {
        alive(self.pid, self.pid_start)
    }
}

/// A posted notice; dropping it takes it down.
#[derive(Debug)]
pub struct Posted(PathBuf);

impl Posted {
    /// The notice's file.
    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Posted {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// The directory of this user's notices, made with mode 0700 when it is
/// missing. `None` when there is none to use: no home for it, or a
/// directory in the shared temporary directory that is not this user's
/// alone.
pub fn directory() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os(DIR_ENV).filter(|v| !v.is_empty()) {
        let dir = PathBuf::from(dir);
        return private_dir(&dir).then_some(dir);
    }
    let base = match std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
        Some(runtime) => PathBuf::from(runtime).join("microvm"),
        None => std::env::temp_dir().join(format!("microvm-{}", unsafe { libc::getuid() })),
    };
    if !private_dir(&base) {
        return None;
    }
    let dir = base.join("machines");
    // Its own path, without the links on the way (a Mac's /var).
    private_dir(&dir).then(|| std::fs::canonicalize(&dir).unwrap_or(dir))
}

/// Makes `dir` with mode 0700 when it is missing; true when it is a
/// directory, not a link, of this user, that no one else may enter.
fn private_dir(dir: &Path) -> bool {
    use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _};
    let _ = std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir);
    match std::fs::symlink_metadata(dir) {
        Ok(meta) => {
            meta.is_dir() && meta.uid() == unsafe { libc::getuid() } && meta.mode() & 0o077 == 0
        }
        Err(_) => false,
    }
}

/// The id of the run in `dir`: 16 hex digits of its path's SHA-256.
pub fn run_id(dir: &Path) -> String {
    use std::os::unix::ffi::OsStrExt as _;
    let mut id = crate::hash::sha256_bytes(dir.as_os_str().as_bytes());
    id.truncate(16);
    id
}

/// Posts the notice of the VMM `pid` that runs `spec` in `dir`, with its
/// API socket `control` where it has one, into [`directory`]. `None` when
/// it cannot be written; the run goes on.
pub fn post(
    spec: &Spec,
    backend: BackendId,
    dir: &Path,
    pid: u32,
    helpers: Vec<Helper>,
    control: Option<PathBuf>,
) -> Option<Posted> {
    post_in(&directory()?, spec, backend, dir, pid, helpers, control)
}

/// [`post`] into `machines`, a directory that exists.
pub fn post_in(
    machines: &Path,
    spec: &Spec,
    backend: BackendId,
    dir: &Path,
    pid: u32,
    helpers: Vec<Helper>,
    control: Option<PathBuf>,
) -> Option<Posted> {
    let notice = Notice {
        format: FORMAT.into(),
        id: run_id(dir),
        backend,
        pid,
        pid_start: process_start(pid),
        started_at_ms: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX)),
        machine: spec.machine,
        dir: dir.to_owned(),
        helpers,
        owner: spec.owner.clone(),
        control,
    };
    let bytes = serde_json::to_vec_pretty(&notice).ok()?;
    let path = machines.join(format!("{}.json", notice.id));
    let partial = machines.join(format!(".{}.{}.partial", notice.id, std::process::id()));
    let _ = std::fs::remove_file(&partial);
    file::write_new(&partial, &bytes, 0o600).ok()?;
    if std::fs::rename(&partial, &path).is_err() {
        let _ = std::fs::remove_file(&partial);
        return None;
    }
    Some(Posted(path))
}

/// The notices in `machines` whose VMM still runs, in the order of their
/// start. A notice whose process has ended is removed; one that cannot be
/// read, or names another format, is passed over and left.
pub fn list(machines: &Path) -> Vec<Notice> {
    // Notices are read without following a link, and a Mac's temporary
    // directory lies behind one (/var is /private/var): read them from
    // the directory's own path.
    let machines = &std::fs::canonicalize(machines).unwrap_or_else(|_| machines.to_owned());
    let Ok(entries) = std::fs::read_dir(machines) else {
        return Vec::new();
    };
    let mut notices = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if name.starts_with('.') || !name.ends_with(".json") {
            continue;
        }
        let Ok(bytes) = file::read_regular(&path, MAX_NOTICE, Links::One) else {
            continue;
        };
        let Ok(notice) = serde_json::from_slice::<Notice>(&bytes) else {
            continue;
        };
        if notice.format != FORMAT || format!("{}.json", notice.id) != name {
            continue;
        }
        if notice.alive() {
            notices.push(notice);
        } else {
            let _ = std::fs::remove_file(&path);
        }
    }
    notices.sort_by(|a, b| (a.started_at_ms, &a.id).cmp(&(b.started_at_ms, &b.id)));
    notices
}

/// Whether the process `pid` runs and, when `start` is given, started then.
pub fn alive(pid: u32, start: Option<u64>) -> bool {
    match start {
        Some(start) => process_start(pid) == Some(start),
        None => {
            let Ok(pid) = libc::pid_t::try_from(pid) else {
                return false;
            };
            // Signal 0 checks without sending; EPERM: it runs, as another user.
            let sent = unsafe { libc::kill(pid, 0) };
            sent == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
        }
    }
}

/// When the process `pid` started: on Linux in clock ticks after boot
/// (field 22 of `/proc/<pid>/stat`), on macOS in microseconds since the
/// Unix epoch. Only equal or not: the same process has the same start.
/// `None` where there is no such process, or no way to ask.
pub fn process_start(pid: u32) -> Option<u64> {
    #[cfg(target_os = "macos")]
    {
        crate::monitor::darwin::start(pid)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        crate::monitor::stat_fields(&text)?.get(19)?.parse().ok()
    }
}

/// The parent of the process `pid`, where it can be asked.
pub fn process_parent(pid: u32) -> Option<u32> {
    #[cfg(target_os = "macos")]
    {
        crate::monitor::darwin::parent(pid)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        crate::monitor::stat_fields(&text)?.get(1)?.parse().ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spec::Root;

    fn spec() -> Spec {
        let mut spec = Spec::new(
            Machine {
                cpus: 2,
                memory_mib: 512,
            },
            Root::Files { files: Vec::new() },
            vec!["true".into()],
            "/",
            1000,
        );
        spec.owner = Some(Owner::new("kai", "agent", "run-1"));
        spec
    }

    #[test]
    fn a_posted_notice_is_listed_until_it_is_dropped() {
        let machines = tempfile::tempdir().unwrap();
        let run = Path::new("/runs/one");
        let posted = post_in(
            machines.path(),
            &spec(),
            BackendId::Firecracker,
            run,
            std::process::id(),
            vec![Helper::new("egress", std::process::id())],
            None,
        )
        .unwrap();
        let listed = list(machines.path());
        assert_eq!(listed.len(), 1);
        let notice = &listed[0];
        assert_eq!(notice.id, run_id(run));
        assert_eq!(notice.machine.cpus, 2);
        assert_eq!(notice.owner.as_ref().unwrap().kind, "agent");
        assert_eq!(notice.helpers[0].role, "egress");
        if cfg!(any(target_os = "linux", target_os = "macos")) {
            assert!(notice.pid_start.is_some());
        }
        drop(posted);
        assert!(list(machines.path()).is_empty());
    }

    #[test]
    fn a_notice_of_an_ended_process_is_removed() {
        let machines = tempfile::tempdir().unwrap();
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let pid = child.id();
        let posted = post_in(
            machines.path(),
            &spec(),
            BackendId::Libkrun,
            Path::new("/runs/two"),
            pid,
            Vec::new(),
            None,
        )
        .unwrap();
        let path = posted.path().to_owned();
        child.wait().unwrap();
        std::mem::forget(posted);
        assert!(list(machines.path()).is_empty());
        assert!(!path.exists());
    }

    #[test]
    fn a_notice_of_another_start_or_format_is_not_listed() {
        let machines = tempfile::tempdir().unwrap();
        let posted = post_in(
            machines.path(),
            &spec(),
            BackendId::Firecracker,
            Path::new("/runs/three"),
            std::process::id(),
            Vec::new(),
            None,
        )
        .unwrap();
        let text = std::fs::read_to_string(posted.path()).unwrap();
        let mut notice: Notice = serde_json::from_str(&text).unwrap();
        notice.format = "microvm-machine/2".into();
        std::fs::remove_file(posted.path()).unwrap();
        std::fs::write(posted.path(), serde_json::to_vec(&notice).unwrap()).unwrap();
        assert!(list(machines.path()).is_empty());
        assert!(posted.path().exists(), "another format is left as it is");
        if cfg!(any(target_os = "linux", target_os = "macos")) {
            notice.format = FORMAT.into();
            notice.pid_start = notice.pid_start.map(|s| s + 1);
            std::fs::remove_file(posted.path()).unwrap();
            std::fs::write(posted.path(), serde_json::to_vec(&notice).unwrap()).unwrap();
            assert!(list(machines.path()).is_empty());
            assert!(!posted.path().exists(), "another start is a stale notice");
        }
    }

    #[test]
    fn an_owner_field_with_a_control_character_is_refused() {
        let mut spec = spec();
        spec.owner.as_mut().unwrap().label = Some("a\nb".into());
        assert!(spec.owner.as_ref().unwrap().validate().is_err());
        spec.owner.as_mut().unwrap().label = Some("kai / default".into());
        assert!(spec.owner.as_ref().unwrap().validate().is_ok());
        spec.owner.as_mut().unwrap().id = String::new();
        assert!(spec.owner.as_ref().unwrap().validate().is_err());
    }
}
