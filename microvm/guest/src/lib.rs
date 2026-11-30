//! The guest side of a run: what the host and the init (the program
//! `microvm-init`, PID 1 of every VM) pass between them on the job drive,
//! `microvm-guest/1` (`contracts/microvm-guest-1.md`), and how the init
//! runs the command ([`command`]).
//!
//! The job drive, as the host writes it and the guest sees it at `/job`:
//!
//! ```text
//! job.json         the job (Job)
//! tree/            the work tree; the command's directory by default
//! home/            the home of a command that does not run as root
//! out/stdout       what the command wrote to standard output
//! out/stderr       what it wrote to standard error; the init's own line
//!                  too when the command did not start
//! out/status.json  how it ended (Status), written by the init after it
//! upper/, work/    the overlay's upper layer, unless it has a drive of its own
//! ```
//!
//! Root in the guest can change anything on the job drive, its status
//! included; that tells nothing it could not say by its exit status.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

#[cfg(target_os = "linux")]
pub mod command;
pub mod control;
#[cfg(target_os = "linux")]
pub mod merge;
pub mod mux;
#[cfg(target_os = "linux")]
pub mod tree;

/// The format of `job.json` and `status.json`.
pub const FORMAT: &str = "microvm-guest/1";

/// The job, relative to the job drive's root.
pub const JOB_FILE: &str = "job.json";
/// The work tree, relative to the job drive's root.
pub const TREE_DIR: &str = "tree";
/// The home of a command that does not run as root, relative to the job
/// drive's root: the init makes it, mode 0700, and gives it, with the
/// tree, to the command's user.
pub const HOME_DIR: &str = "home";
/// The command's output and the status, relative to the job drive's root.
pub const OUT_DIR: &str = "out";
/// Standard output, relative to [`OUT_DIR`].
pub const STDOUT_FILE: &str = "stdout";
/// Standard error, relative to [`OUT_DIR`].
pub const STDERR_FILE: &str = "stderr";
/// The status, relative to [`OUT_DIR`].
pub const STATUS_FILE: &str = "status.json";

/// The largest `job.json` the init reads.
pub const MAX_JOB_BYTES: u64 = 1 << 20;

/// The most layers a run takes; the drives run out at `/dev/vdz`.
pub const MAX_LAYERS: u32 = 8;

/// What the init runs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Job {
    /// [`FORMAT`]; the init refuses another.
    pub format: String,
    /// The init operation; omitted for ordinary command jobs.
    #[serde(default, skip_serializing_if = "JobKind::is_command")]
    pub kind: JobKind,
    /// The program and its arguments. The program is looked up on the
    /// `PATH` of `env` unless it holds a `/`.
    pub argv: Vec<String>,
    /// The command's whole environment; nothing else is passed on.
    pub env: BTreeMap<String, String>,
    /// The command's directory in the guest.
    pub cwd: String,
    /// The user id the command runs as.
    pub uid: u32,
    /// The group id the command runs as.
    pub gid: u32,
    /// Non-default tree placement in the image root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tree_at: Option<String>,
    /// Copy the staged input to `tree_at` before the command.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub tree_input: bool,
    /// Copy the selected output back after the command.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub tree_output: bool,
    /// Names or leading-* suffix patterns excluded from output.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tree_exclude: Vec<String>,
    /// Prepare `/home/<uid>` in the root instead of the transient job home.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub home_root: bool,
    /// Milliseconds from the command's start until the init ends it.
    pub timeout_ms: u64,
    /// How many read-only layers lie between the image and the upper
    /// layer: the drives after the job drive, `/dev/vdc` on, the last one
    /// given on top.
    #[serde(default)]
    pub layers: u32,
    /// Whether the overlay's upper layer goes to a drive of its own, the
    /// last drive, instead of to the job drive; the host keeps that drive
    /// as a layer.
    #[serde(default)]
    pub upper_out: bool,
    /// Allowed incoming host connections to these guest loopback ports.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub incoming: Vec<u16>,
    /// The ports: for each, the init listens on the guest's
    /// `127.0.0.1:<port>` and passes every connection on to the host, as
    /// [`Job::ports_over`] says.
    #[serde(default)]
    pub ports: Vec<u16>,
    /// How the ports reach the host; absent: over vsock.
    #[serde(default, skip_serializing_if = "PortsOver::is_vsock")]
    pub ports_over: PortsOver,
}

/// An init operation, never an image-provided merge executable.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum JobKind {
    /// Run the configured command.
    #[default]
    Command,
    /// Merge the last two layers relative to the image/profile below them.
    Merge,
}
impl JobKind {
    /// The default operation, omitted on the wire.
    pub fn is_command(&self) -> bool {
        *self == Self::Command
    }
}

/// How the guest's ports reach the host.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PortsOver {
    /// Each connection over vsock to the host's same port.
    #[default]
    Vsock,
    /// Every connection as a stream of `microvm-ports/1` ([`mux`]) over
    /// the console port named [`mux::PORT_NAME`].
    Console,
}

impl PortsOver {
    /// Whether it is [`PortsOver::Vsock`], the default.
    pub fn is_vsock(&self) -> bool {
        *self == PortsOver::Vsock
    }
}

impl Job {
    /// Reads a job from the bytes of `job.json` and checks what the init
    /// relies on: the format, a program, at most [`MAX_LAYERS`] layers.
    pub fn from_json(bytes: &[u8]) -> Result<Job, String> {
        if bytes.len() as u64 > MAX_JOB_BYTES {
            return Err(format!(
                "the job has {} bytes, more than {MAX_JOB_BYTES}",
                bytes.len()
            ));
        }
        let job: Job = serde_json::from_slice(bytes).map_err(|err| err.to_string())?;
        if job.format != FORMAT {
            return Err(format!(
                "the job's format is {:?}; this init reads {FORMAT}",
                job.format
            ));
        }
        if job.argv.is_empty() {
            return Err("the job names no program".into());
        }
        if job.kind == JobKind::Merge && (job.layers < 2 || !job.upper_out) {
            return Err("a merge needs two state layers and an output drive".into());
        }
        if job.layers > MAX_LAYERS {
            return Err(format!(
                "the job names {} layers; at most {MAX_LAYERS} are taken",
                job.layers
            ));
        }
        Ok(job)
    }
}

/// The device of the drive at `index` in the order the host attaches
/// them: 0 is `/dev/vda`, the image; 1 the job drive; then the layers; then
/// the upper drive.
pub fn drive(index: u32) -> String {
    let letter = char::from(b'a' + u8::try_from(index).unwrap_or(25).min(25));
    format!("/dev/vd{letter}")
}

/// How the command ended, as the init saw it. (Not `deny_unknown_fields`:
/// serde does not take it together with `flatten`; the format is the
/// check.)
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    /// [`FORMAT`]; the host refuses another.
    pub format: String,
    /// How it ended.
    #[serde(flatten)]
    pub ending: Ending,
    /// Milliseconds from the command's start to its end, measured in the
    /// guest; absent when it did not start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command_ms: Option<u64>,
}

/// How a command ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "kebab-case")]
pub enum Ending {
    /// It ended by itself with an exit status. A program that could not be
    /// started ends as a shell says: 127 when it is not there, 126 when it
    /// cannot be run.
    Exited {
        /// The exit status.
        exit_code: i32,
    },
    /// A signal ended it.
    Signalled {
        /// The signal's number.
        signal: i32,
    },
    /// The init completed a host-requested stop.
    Stopped,
    /// The init ended it at the job's time limit.
    TimedOut,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job() -> String {
        r#"{"format":"microvm-guest/1","argv":["true"],"env":{},"cwd":"/job/tree","uid":0,"gid":0,"timeout_ms":600000}"#.into()
    }

    #[test]
    fn a_status_is_flat_json_and_an_unmeasured_time_is_absent() {
        let status = Status {
            format: FORMAT.into(),
            ending: Ending::Exited { exit_code: 7 },
            command_ms: Some(310),
        };
        let text = serde_json::to_string(&status).unwrap();
        assert_eq!(
            text,
            r#"{"format":"microvm-guest/1","outcome":"exited","exit_code":7,"command_ms":310}"#
        );
        assert_eq!(serde_json::from_str::<Status>(&text).unwrap(), status);
        let timed_out: Status =
            serde_json::from_str(r#"{"format":"microvm-guest/1","outcome":"timed-out"}"#).unwrap();
        assert_eq!(
            (timed_out.ending, timed_out.command_ms),
            (Ending::TimedOut, None)
        );
    }

    #[test]
    fn drives_are_named_in_order() {
        assert_eq!(drive(0), "/dev/vda");
        assert_eq!(drive(1), "/dev/vdb");
        assert_eq!(drive(2 + MAX_LAYERS), "/dev/vdk");
    }

    #[test]
    fn a_job_reads_when_it_is_one_this_init_runs() {
        assert_eq!(Job::from_json(job().as_bytes()).unwrap().argv, ["true"]);
        for (bad, why) in [
            (job().replace("}", r#","network":true}"#), "an unknown key"),
            (
                job().replace("microvm-guest/1", "microvm-guest/2"),
                "another format",
            ),
            (job().replace(r#"["true"]"#, "[]"), "no program"),
            (job().replace("}", r#","layers":9}"#), "too many layers"),
        ] {
            assert!(Job::from_json(bad.as_bytes()).is_err(), "{why}");
        }
        let big = vec![b' '; MAX_JOB_BYTES as usize + 1];
        assert!(Job::from_json(&big).is_err());
    }
}
