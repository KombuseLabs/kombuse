//! Runs a job's command and writes how it ended: what the init does once
//! the guest is set up, kept apart from the mounts so that it also runs as
//! an ordinary process in the tests.

use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write as _};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use crate::{Ending, FORMAT, Job, OUT_DIR, STATUS_FILE, STDERR_FILE, STDOUT_FILE, Status};

/// Where a command runs.
#[derive(Clone, Debug)]
pub struct Layout {
    /// The job drive, as mounted where the runner sees it.
    pub drive: PathBuf,
    /// The directory the command is changed into as its root before the
    /// job's directory; `None`: the runner's own root.
    pub root: Option<PathBuf>,
    /// Whether the command takes on the job's user and group, and drops
    /// supplementary groups. Only root may.
    pub switch_user: bool,
    /// Whether every other process is killed and reaped after the command:
    /// right for PID 1, which owns the whole guest, and never otherwise.
    pub reap_all: bool,
}

/// Reads `job.json` from the job drive.
pub fn read_job(drive: &Path) -> Result<Job, String> {
    let path = drive.join(crate::JOB_FILE);
    let size = fs::metadata(&path)
        .map_err(|err| format!("read {}: {err}", path.display()))?
        .len();
    if size > crate::MAX_JOB_BYTES {
        return Err(format!(
            "{} has {size} bytes, more than {}",
            path.display(),
            crate::MAX_JOB_BYTES
        ));
    }
    let bytes = fs::read(&path).map_err(|err| format!("read {}: {err}", path.display()))?;
    Job::from_json(&bytes).map_err(|err| format!("{}: {err}", path.display()))
}

/// Runs the job's command as `layout` says, with standard input closed and
/// its output in `out/` of the job drive, ends it at its time limit, and
/// returns how it ended. A program that does not start ends as a shell
/// says (127, 126), with a line on its standard error.
pub fn run(job: &Job, layout: &Layout) -> Result<Status, String> {
    run_control(job, layout, &crate::control::Stop::default())
}

/// Runs with a dedicated stop request; SIGTERM is followed by a bounded
/// grace period and SIGKILL. Only this thread signals and reaps the child.
pub fn run_control(
    job: &Job,
    layout: &Layout,
    stop: &crate::control::Stop,
) -> Result<Status, String> {
    let out = layout.drive.join(OUT_DIR);
    mkdir(&out)?;
    let file = |name: &str| out.join(name);
    let stdout = File::create(file(STDOUT_FILE)).map_err(|err| format!("create stdout: {err}"))?;
    let stderr = File::create(file(STDERR_FILE)).map_err(|err| format!("create stderr: {err}"))?;
    let root = match &layout.root {
        Some(root) => Some(c_path(root)?),
        None => None,
    };
    let cwd = CString::new(job.cwd.as_str()).map_err(|_| "the job's cwd holds a NUL".to_owned())?;
    let (uid, gid, switch) = (job.uid, job.gid, layout.switch_user);

    let mut command = std::process::Command::new(&job.argv[0]);
    command
        .args(&job.argv[1..])
        .env_clear()
        .envs(&job.env)
        .stdin(Stdio::null())
        .stdout(stdout)
        .stderr(stderr)
        .process_group(0);
    // SAFETY: between fork and exec only system calls run, on strings made
    // before the fork; nothing there allocates or takes a lock.
    unsafe {
        command.pre_exec(move || {
            if let Some(root) = &root {
                check(libc::chroot(root.as_ptr()))?;
            }
            check(libc::chdir(cwd.as_ptr()))?;
            if switch {
                check(libc::setgroups(0, std::ptr::null()))?;
                check(libc::setgid(gid))?;
                check(libc::setuid(uid))?;
            }
            Ok(())
        });
    }

    let started = Instant::now();
    let child = match command.spawn() {
        Ok(child) => child,
        Err(err) => {
            let (code, why) = match err.kind() {
                io::ErrorKind::NotFound => (127, "not found".to_owned()),
                io::ErrorKind::PermissionDenied => (126, "permission denied".to_owned()),
                _ => (126, err.to_string()),
            };
            let line = format!("microvm-init: {}: {why}\n", job.argv[0]);
            OpenOptions::new()
                .append(true)
                .open(file(STDERR_FILE))
                .and_then(|mut f| f.write_all(line.as_bytes()))
                .map_err(|err| format!("write stderr: {err}"))?;
            return Ok(Status {
                format: FORMAT.into(),
                ending: Ending::Exited { exit_code: code },
                command_ms: None,
            });
        }
    };
    let pid = i32::try_from(child.id()).map_err(|err| err.to_string())?;
    drop(child);

    let limit = Duration::from_millis(job.timeout_ms);
    let mut stopping = None;
    let mut timed_out = false;
    let status = loop {
        let mut status = 0;
        // SAFETY: a plain system call writing to a local. No other thread
        // reaps this child; its pid cannot be reused before this wait.
        let ended = unsafe {
            libc::waitpid(
                if layout.reap_all { -1 } else { pid },
                &mut status,
                libc::WNOHANG,
            )
        };
        if ended == pid {
            break status;
        }
        if ended > 0 {
            continue;
        }
        if ended < 0 {
            if io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return Err(format!("the command, process {pid}, vanished"));
        }
        let now = Instant::now();
        // A stop already told the command to end: its grace period, not the
        // time limit, now decides when SIGKILL follows.
        let signal = if stopping.is_none() && started.elapsed() >= limit {
            timed_out = true;
            Some(libc::SIGKILL)
        } else if stopping.is_some_and(|at| now.duration_since(at) >= crate::control::GRACE) {
            Some(libc::SIGKILL)
        } else if stopping.is_none() && stop.requested() {
            stopping = Some(now);
            Some(libc::SIGTERM)
        } else {
            None
        };
        if let Some(signal) = signal {
            // SAFETY: PID 1 owns all guest processes; an ordinary test
            // runner signals only the group it created.
            unsafe { libc::kill(if layout.reap_all { -1 } else { -pid }, signal) };
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let ran = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let ending = if timed_out {
        Ending::TimedOut
    } else if stopping.is_some() {
        Ending::Stopped
    } else if libc::WIFEXITED(status) {
        Ending::Exited {
            exit_code: libc::WEXITSTATUS(status),
        }
    } else {
        Ending::Signalled {
            signal: libc::WTERMSIG(status),
        }
    };
    if layout.reap_all {
        // What the command left running, in its group or not, ends now.
        // SAFETY: plain system calls; -1 is every process but the caller.
        unsafe { libc::kill(-1, libc::SIGKILL) };
        while wait_any(-1).is_some() {}
    } else {
        // SAFETY: a plain system call on the command's own group.
        unsafe { libc::kill(-pid, libc::SIGKILL) };
    }
    Ok(Status {
        format: FORMAT.into(),
        ending,
        command_ms: Some(ran),
    })
}

/// Writes the status where the host reads it, and flushes it to the drive.
pub fn write_status(drive: &Path, status: &Status) -> io::Result<()> {
    let path = drive.join(OUT_DIR).join(STATUS_FILE);
    let _ = fs::remove_file(&path);
    let mut file = File::create(&path)?;
    serde_json::to_writer(&mut file, status)?;
    file.sync_all()
}

/// One ended child among `which` (a pid, or -1 for any) and its wait
/// status; `None` when there is none left.
fn wait_any(which: i32) -> Option<(i32, i32)> {
    loop {
        let mut status = 0;
        // SAFETY: a plain system call with a pointer to a local.
        let pid = unsafe { libc::waitpid(which, &mut status, 0) };
        if pid > 0 {
            return Some((pid, status));
        }
        if pid < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        return None;
    }
}

fn mkdir(path: &Path) -> Result<(), String> {
    match fs::create_dir(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(err) => Err(format!("mkdir {}: {err}", path.display())),
    }
}

fn c_path(path: &Path) -> Result<CString, String> {
    use std::os::unix::ffi::OsStrExt as _;
    CString::new(path.as_os_str().as_bytes()).map_err(|_| format!("{} holds a NUL", path.display()))
}

/// A system call's result as an `io::Result`.
pub(crate) fn check(result: libc::c_int) -> io::Result<()> {
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn job(dir: &Path, argv: &[&str], timeout_ms: u64) -> Job {
        Job {
            format: FORMAT.into(),
            kind: crate::JobKind::Command,
            argv: argv.iter().map(|s| s.to_string()).collect(),
            env: BTreeMap::from([("PATH".into(), "/usr/bin:/bin".into())]),
            cwd: dir.to_str().unwrap().into(),
            uid: 0,
            gid: 0,
            home_root: false,
            tree_at: None,
            tree_input: false,
            tree_output: false,
            tree_exclude: Vec::new(),
            timeout_ms,
            layers: 0,
            upper_out: false,
            ports: vec![],
            incoming: vec![],
            ports_over: crate::PortsOver::Vsock,
        }
    }

    fn layout(dir: &Path) -> Layout {
        Layout {
            drive: dir.to_path_buf(),
            root: None,
            switch_user: false,
            reap_all: false,
        }
    }

    fn read(dir: &Path, name: &str) -> String {
        fs::read_to_string(dir.join(OUT_DIR).join(name)).unwrap()
    }

    #[test]
    fn the_exit_status_and_both_streams_come_back() {
        let temp = tempfile::tempdir().unwrap();
        let d = temp.path();
        let j = job(
            d,
            &["sh", "-c", "pwd; echo err >&2; echo \"$HOME\"; exit 7"],
            10_000,
        );
        let status = run(&j, &layout(d)).unwrap();
        assert_eq!(status.ending, Ending::Exited { exit_code: 7 });
        assert!(status.command_ms.is_some());
        // Only the job's environment: no HOME was given.
        assert_eq!(read(d, STDOUT_FILE), format!("{}\n\n", d.display()));
        assert_eq!(read(d, STDERR_FILE), "err\n");
        write_status(d, &status).unwrap();
        let back: Status = serde_json::from_str(&read(d, STATUS_FILE)).unwrap();
        assert_eq!(back, status);
    }

    #[test]
    fn a_program_that_is_not_there_ends_with_127_and_a_line() {
        let temp = tempfile::tempdir().unwrap();
        let d = temp.path();
        let status = run(&job(d, &["/no/such/program"], 10_000), &layout(d)).unwrap();
        assert_eq!(status.ending, Ending::Exited { exit_code: 127 });
        assert_eq!(status.command_ms, None);
        assert_eq!(
            read(d, STDERR_FILE),
            "microvm-init: /no/such/program: not found\n"
        );
    }

    #[test]
    fn the_time_limit_ends_the_command_and_what_it_started() {
        let temp = tempfile::tempdir().unwrap();
        let d = temp.path();
        let started = Instant::now();
        let j = job(d, &["sh", "-c", "sleep 30 & sleep 30"], 300);
        let status = run(&j, &layout(d)).unwrap();
        assert_eq!(status.ending, Ending::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn a_signal_is_told_apart_from_an_exit() {
        let temp = tempfile::tempdir().unwrap();
        let d = temp.path();
        let status = run(&job(d, &["sh", "-c", "kill -TERM $$"], 10_000), &layout(d)).unwrap();
        assert_eq!(
            status.ending,
            Ending::Signalled {
                signal: libc::SIGTERM
            }
        );
    }

    #[test]
    fn a_job_file_is_read_and_checked() {
        let temp = tempfile::tempdir().unwrap();
        let d = temp.path();
        let j = job(d, &["true"], 1000);
        fs::write(d.join(crate::JOB_FILE), serde_json::to_vec(&j).unwrap()).unwrap();
        assert_eq!(read_job(d).unwrap(), j);
        fs::write(d.join(crate::JOB_FILE), b"{}").unwrap();
        assert!(read_job(d).is_err());
    }
    #[test]
    fn stop_allows_a_term_handler_to_flush() {
        let temp = tempfile::tempdir().unwrap();
        let d = temp.path();
        let stop = crate::control::Stop::default();
        let request = stop.clone();
        let ready = d.join("ready");
        let thread = std::thread::spawn(move || {
            let until = Instant::now() + Duration::from_secs(5);
            while !ready.exists() && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(5));
            }
            request.request();
        });
        let status = run_control(&job(d, &["sh", "-c", "trap 'echo saved > saved; exit 0' TERM; touch ready; while :; do sleep 1; done"], 10_000), &layout(d), &stop).unwrap();
        thread.join().unwrap();
        assert_eq!(status.ending, Ending::Stopped);
        assert_eq!(fs::read_to_string(d.join("saved")).unwrap(), "saved\n");
    }

    #[test]
    fn stop_kills_a_command_that_ignores_term_within_the_grace_period() {
        let temp = tempfile::tempdir().unwrap();
        let d = temp.path();
        let stop = crate::control::Stop::default();
        let request = stop.clone();
        let ready = d.join("ready");
        let thread = std::thread::spawn(move || {
            let until = Instant::now() + Duration::from_secs(5);
            while !ready.exists() && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(5));
            }
            request.request();
        });
        let started = Instant::now();
        let status = run_control(
            &job(
                d,
                &[
                    "sh",
                    "-c",
                    "trap '' TERM; touch ready; while :; do sleep 1; done",
                ],
                10_000,
            ),
            &layout(d),
            &stop,
        )
        .unwrap();
        thread.join().unwrap();
        assert_eq!(status.ending, Ending::Stopped);
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn stop_grace_is_not_preempted_when_time_limit_expires_mid_shutdown() {
        let temp = tempfile::tempdir().unwrap();
        let d = temp.path();
        let stop = crate::control::Stop::default();
        let request = stop.clone();
        let ready = d.join("ready");
        let thread = std::thread::spawn(move || {
            let until = Instant::now() + Duration::from_secs(5);
            while !ready.exists() && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(5));
            }
            request.request();
        });
        // timeout_ms is shorter than the TERM handler's flush time, but stop
        // arrives before the timeout so GRACE (not limit) must govern exit.
        let status = run_control(
            &job(
                d,
                &[
                    "sh",
                    "-c",
                    "trap 'sleep 0.35; echo flushed > flushed; exit 0' TERM; touch ready; while :; do sleep 0.05; done",
                ],
                250,
            ),
            &layout(d),
            &stop,
        )
        .unwrap();
        thread.join().unwrap();
        assert_eq!(status.ending, Ending::Stopped);
        assert_eq!(fs::read_to_string(d.join("flushed")).unwrap(), "flushed\n");
    }
}
