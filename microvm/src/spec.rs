//! What to run, in what, with how much: `microvm-spec/1`, the same for
//! every backend (`contracts/microvm-spec-1.md`).
//!
//! A spec names what a run needs, never how a backend provides it: the VMM,
//! the kernel and the init belong to the backend, which is set up once.
//! What a backend cannot do is refused before anything starts
//! ([`crate::backend::Capabilities::missing`]); nothing in a spec is ever
//! ignored.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::hash;
use crate::{Artifact, TreeSource};

/// The format a spec names.
pub const SPEC_FORMAT: &str = "microvm-spec/1";

/// The least memory a VM is given, in MiB: a kernel boots in no less.
pub const MIN_MEMORY_MIB: u32 = 128;

/// One run: the machine, its root file system, the command, the tree, and
/// the ways out.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Spec {
    /// [`SPEC_FORMAT`].
    pub format: String,
    /// Processors and memory.
    pub machine: Machine,
    /// The init operation; defaults to running a command.
    #[serde(default, skip_serializing_if = "RunKind::is_command")]
    pub kind: RunKind,
    /// The guest's file system.
    pub root: Root,
    /// The program, its environment and its time limit.
    pub command: Command,
    /// The work tree: what is copied in, and whether it comes back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tree: Option<Tree>,
    /// Host files copied into the guest, each to its own path.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<GuestFile>,
    /// Directories made in the guest beside the files, absolute paths, for
    /// a directory that holds no file.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub directories: Vec<String>,
    /// Requested job and upper drive size in MiB; absent: size from inputs.
    /// Image roots only. Too small for the staged inputs is refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_mib: Option<u64>,
    /// Host Unix listeners forwarded only to guest loopback ports.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ways_in: Vec<PortIn>,
    /// Ways out of the guest; none means the guest reaches nothing.
    #[serde(default, skip_serializing_if = "WaysOut::is_empty")]
    pub ways_out: WaysOut,
    /// Who started the run, for whoever lists the running machines
    /// ([`crate::machines`]); the run itself never reads it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<Owner>,
}

/// The longest [`Owner`] field, in bytes.
pub const MAX_OWNER_FIELD: usize = 256;

/// Who started a run and what it is to them: a label for the programs that
/// list running machines, and the name they stop it by. microvm writes it
/// down and interprets none of it.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Owner {
    /// The program that started the run: `room`, `kai`.
    pub program: String,
    /// What the run is to that program: `workspace`, `ab-arm`, `agent`.
    pub kind: String,
    /// The program's own name of it: a workspace id, a run's directory name.
    pub id: String,
    /// What a person reads; absent: `kind` and `id`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

impl Owner {
    /// An owner without a label.
    pub fn new(program: &str, kind: &str, id: &str) -> Owner {
        Owner {
            program: program.into(),
            kind: kind.into(),
            id: id.into(),
            label: None,
        }
    }

    /// This owner with `label`, its control characters replaced by spaces
    /// and cut to [`MAX_OWNER_FIELD`] bytes at a character's boundary, so
    /// that any text a person gave a thing makes a valid label.
    pub fn labelled(mut self, label: &str) -> Owner {
        let mut text: String = label
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();
        let mut end = text.len().min(MAX_OWNER_FIELD);
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
        self.label = Some(text);
        self
    }

    /// Each field holds at most [`MAX_OWNER_FIELD`] bytes and no control
    /// character; `program`, `kind` and `id` are not empty.
    pub fn validate(&self) -> Result<()> {
        let fields = [
            ("program", Some(&self.program)),
            ("kind", Some(&self.kind)),
            ("id", Some(&self.id)),
            ("label", self.label.as_ref()),
        ];
        for (name, value) in fields {
            let Some(value) = value else { continue };
            if (name != "label" && value.is_empty())
                || value.len() > MAX_OWNER_FIELD
                || value.chars().any(char::is_control)
            {
                return Err(Error::Refused(format!(
                    "owner.{name} must be 1 to {MAX_OWNER_FIELD} bytes without control characters"
                )));
            }
        }
        Ok(())
    }
}

/// What the guest init does.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RunKind {
    /// Execute the configured command.
    #[default]
    Command,
    /// Merge the last two layers, relative to the base image/profile layers.
    Merge,
}
impl RunKind {
    /// Whether this is the default operation.
    pub fn is_command(&self) -> bool {
        *self == Self::Command
    }
}

/// Processors and memory of the VM.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Machine {
    /// Processors, at least 1.
    pub cpus: u32,
    /// Memory in MiB, at least [`MIN_MEMORY_MIB`].
    pub memory_mib: u32,
}

/// The guest's root file system.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "snake_case")]
pub enum Root {
    /// A file system image (squashfs or ext4), with read-only layers over
    /// it, the last on top.
    Image {
        /// The image.
        image: Artifact,
        /// Layers over it, bottom first.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        layers: Vec<Artifact>,
        /// Where what the command wrote outside its tree is kept, as a new
        /// layer, when it exits with 0; must not exist yet.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        keep_upper: Option<PathBuf>,
    },
    /// Single pinned files at fixed guest paths: a program and the loader
    /// and libraries it needs, nothing else.
    Files {
        /// The files.
        files: Vec<GuestFile>,
    },
}

/// A host file at a path in the guest.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GuestFile {
    /// The absolute path in the guest.
    pub guest_path: String,
    /// The pinned host file.
    pub artifact: Artifact,
}

/// The program the guest's init starts. No shell runs it unless it names
/// one, and it inherits no environment.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Command {
    /// The program and its arguments; at least the program.
    pub argv: Vec<String>,
    /// The whole environment.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// The directory it starts in, absolute.
    pub cwd: String,
    /// Who it runs as; absent: root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<User>,
    /// Where the init prepares the home; root homes survive in a kept upper.
    #[serde(default, skip_serializing_if = "Home::is_job")]
    pub home: Home,
    /// Milliseconds it may run; the guest ends it then.
    pub timeout_ms: u64,
}

/// Where a command's home is prepared.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Home {
    /// Transient home on the job drive (the original behavior).
    #[default]
    Job,
    /// Persistent home at `/home/<uid>` in an image's writable overlay.
    Root,
}

impl Home {
    /// Whether this is the default placement.
    pub fn is_job(&self) -> bool {
        *self == Self::Job
    }
}

/// A user and group id in the guest.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct User {
    /// The user id.
    pub uid: u32,
    /// The group id.
    pub gid: u32,
}

/// The work tree.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Tree {
    /// What is copied in, checked against its digest; absent: an empty
    /// tree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<TreeSource>,
    /// An absolute path inside the image root; absent: `/job/tree`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<String>,
    /// Names (or edge-* prefix/suffix patterns) omitted from tree output.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclude: Vec<String>,
    /// Whether the tree, as the command left it, comes back into the run
    /// directory.
    #[serde(default)]
    pub output: bool,
}

/// A host connection to a guest loopback service.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PortIn {
    /// The TCP port on the guest's 127.0.0.1.
    pub guest: u16,
    /// A new absolute Unix socket path on the host.
    pub from: PathBuf,
}

/// Ways out of the guest.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WaysOut {
    /// For each, the guest's `127.0.0.1:<guest>` reaches a socket or an
    /// address of the host.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ports: Vec<Port>,
    /// A proxy on the guest's `127.0.0.1:`[`EGRESS_PORT`] that lets through
    /// only the hosts it names, with the proxy variables set for the
    /// command.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub egress: Option<Egress>,
}

impl WaysOut {
    /// Whether there is no way out at all.
    pub fn is_empty(&self) -> bool {
        self.ports.is_empty() && self.egress.is_none()
    }
}

/// The guest port the egress takes.
pub const EGRESS_PORT: u16 = 3128;

/// What the egress lets through.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Egress {
    /// The hosts, as `host:port` or `*.name:port` for every name below
    /// `name`; none lets nothing through.
    #[serde(default)]
    pub allow: Vec<String>,
    /// Learn mode: every host is let through, and those `allow` does not
    /// name are recorded. What such a run wrote is never kept as a layer.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub learn: bool,
}

/// The guest's `127.0.0.1:<guest>` reaches `to`.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Port {
    /// The port the command connects to in the guest.
    pub guest: u16,
    /// What it reaches on the host.
    pub to: PortTarget,
}

/// What a port reaches on the host.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "snake_case")]
pub enum PortTarget {
    /// A Unix socket, by absolute path.
    Unix(PathBuf),
    /// A TCP address, `host:port`.
    Tcp(String),
}

impl Spec {
    /// A spec of `argv` in `cwd` on `root`, with nothing else: no tree, no
    /// files, no way out, root as the user.
    pub fn new(
        machine: Machine,
        root: Root,
        argv: Vec<String>,
        cwd: &str,
        timeout_ms: u64,
    ) -> Spec {
        Spec {
            format: SPEC_FORMAT.into(),
            kind: RunKind::Command,
            machine,
            root,
            command: Command {
                argv,
                env: BTreeMap::new(),
                cwd: cwd.into(),
                user: None,
                home: Home::Job,
                timeout_ms,
            },
            tree: None,
            files: Vec::new(),
            directories: Vec::new(),
            disk_mib: None,
            ways_out: WaysOut::default(),
            ways_in: Vec::new(),
            owner: None,
        }
    }

    /// A merge job. `root` supplies the image, optional profile layers,
    /// then the previous state and session upper, and a fresh output path.
    /// The reserved command descriptor is not executed in the image.
    pub fn merge(machine: Machine, root: Root, timeout_ms: u64) -> Self {
        let mut spec = Self::new(machine, root, vec!["microvm-merge".into()], "/", timeout_ms);
        spec.kind = RunKind::Merge;
        spec
    }

    /// Checks what holds for every backend; what a backend cannot do is
    /// [`crate::backend::Capabilities::missing`]'s to say. Reads no file.
    pub fn validate(&self) -> Result<()> {
        let refuse = |what: String| Err(Error::Refused(what));
        if self.format != SPEC_FORMAT {
            return refuse(format!(
                "the spec's format is {:?}, not {SPEC_FORMAT}",
                self.format
            ));
        }
        if self.kind == RunKind::Merge
            && (!matches!(&self.root, Root::Image { layers, keep_upper: Some(_), .. } if layers.len() >= 2)
                || self.tree.is_some()
                || !self.files.is_empty()
                || !self.directories.is_empty()
                || !self.ways_out.is_empty()
                || !self.ways_in.is_empty()
                || self.command.argv != ["microvm-merge"]
                || self.command.cwd != "/"
                || self.command.user.is_some()
                || self.command.home != Home::Job
                || !self.command.env.is_empty())
        {
            return refuse("merge requires image/profile layers plus two state layers, an output, and the reserved merge command descriptor; no tree, files, user or network".into());
        }
        if let Some(owner) = &self.owner {
            owner.validate()?;
        }
        if self.machine.cpus == 0 {
            return refuse("a VM has at least one processor".into());
        }
        if self.machine.memory_mib < MIN_MEMORY_MIB {
            return refuse(format!("a VM has at least {MIN_MEMORY_MIB} MiB of memory"));
        }
        if let Some(size) = self.disk_mib
            && (size < 64
                || size > (i64::MAX as u64 >> 20)
                || !matches!(self.root, Root::Image { .. }))
        {
            return refuse(
                "disk_mib requires an image root and a representable size of at least 64 MiB"
                    .into(),
            );
        }
        if let Some(tree) = &self.tree {
            if let Some(at) = &tree.at
                && (!matches!(self.root, Root::Image { .. }) || !root_tree_path(at))
            {
                return refuse("tree.at must be a normal absolute image path outside /job, /proc, /sys, /dev and /tmp".into());
            }
            if tree.exclude.len() > 128
                || tree.exclude.iter().any(|name| {
                    name.is_empty()
                        || name.len() > 255
                        || name.contains('/')
                        || name.contains('\0')
                        || name == "."
                        || name == ".."
                        || name.matches('*').count() > 1
                        || (name.contains('*') && !name.starts_with('*') && !name.ends_with('*'))
                })
            {
                return refuse(
                    "tree.exclude accepts at most 128 names or single edge-* prefix/suffix patterns".into(),
                );
            }
        }
        let c = &self.command;
        if c.home == Home::Root && !matches!(self.root, Root::Image { .. }) {
            return refuse("command.home=root requires an image root".into());
        }
        if c.argv.is_empty() || c.argv[0].is_empty() {
            return refuse("the command names no program".into());
        }
        if c.argv
            .iter()
            .chain(c.env.values())
            .any(|s| s.contains('\0'))
        {
            return refuse("an argument or a value of the environment holds a NUL byte".into());
        }
        if let Some(name) = c.env.keys().find(|k| !env_name(k)) {
            return refuse(format!(
                "{name:?} is not a name of the environment a shell takes"
            ));
        }
        if !c.cwd.starts_with('/') {
            return refuse(format!(
                "the command's directory {:?} is not absolute",
                c.cwd
            ));
        }
        if c.timeout_ms == 0 {
            return refuse("the command's time limit is 0".into());
        }
        match &self.root {
            Root::Image {
                image,
                layers,
                keep_upper,
            } => {
                for artifact in std::iter::once(image).chain(layers) {
                    artifact.check()?;
                }
                if keep_upper.as_ref().is_some_and(|p| !p.is_absolute()) {
                    return refuse("where the upper layer is kept must be an absolute path".into());
                }
            }
            Root::Files { files } => {
                if files.is_empty() {
                    return refuse("a root of files names at least one file".into());
                }
                guest_files(files)?;
            }
        }
        guest_files(&self.files)?;
        let mut directories = std::collections::BTreeSet::new();
        for directory in &self.directories {
            if !guest_path(directory) || !directories.insert(directory.as_str()) {
                return refuse(format!(
                    "{directory:?}: a guest directory must be absolute, without . or .., and named once"
                ));
            }
        }
        if let Some(TreeSource { source, sha256 }) =
            self.tree.as_ref().and_then(|t| t.input.as_ref())
            && (!source.is_absolute() || !hash::is_sha256(sha256))
        {
            return refuse(format!(
                "the tree {} needs an absolute path and a SHA-256 in lower-case hex",
                source.display()
            ));
        }
        if let Some(egress) = &self.ways_out.egress {
            if egress.learn
                && matches!(
                    &self.root,
                    Root::Image {
                        keep_upper: Some(_),
                        ..
                    }
                )
            {
                return refuse(
                    "a learn run lets every host through, so what it wrote is never kept as a layer"
                        .into(),
                );
            }
            if self
                .ways_out
                .ports
                .iter()
                .any(|port| port.guest == EGRESS_PORT)
            {
                return refuse(format!("guest port {EGRESS_PORT} is the egress's"));
            }
            if let Some(rule) = egress
                .allow
                .iter()
                .find(|rule| rule.is_empty() || rule.contains(char::is_whitespace))
            {
                return refuse(format!("{rule:?} is not a host:port rule"));
            }
        }
        let mut incoming = std::collections::BTreeSet::new();
        let mut sockets = std::collections::BTreeSet::new();
        if self.ways_in.len() > 16 {
            return refuse("at most 16 incoming ports are supported".into());
        }
        for port in &self.ways_in {
            if port.guest == 0
                || !incoming.insert(port.guest)
                || !port.from.is_absolute()
                || port.from.file_name().is_none()
                || !sockets.insert(&port.from)
                || port.from.components().any(|c| {
                    matches!(
                        c,
                        std::path::Component::ParentDir | std::path::Component::CurDir
                    )
                })
                || self.ways_out.ports.iter().any(|p| p.guest == port.guest)
                || (port.guest == EGRESS_PORT && self.ways_out.egress.is_some())
            {
                return refuse("incoming ports need distinct nonzero guest ports, unused by ways_out, and distinct absolute socket paths".into());
            }
        }
        let mut guest_ports = std::collections::BTreeSet::new();
        for port in &self.ways_out.ports {
            if port.guest == 0 || !guest_ports.insert(port.guest) {
                return refuse(format!("guest port {} is 0 or named twice", port.guest));
            }
            if let PortTarget::Unix(path) = &port.to
                && !path.is_absolute()
            {
                return refuse(format!(
                    "{}: a socket's path must be absolute",
                    path.display()
                ));
            }
        }
        Ok(())
    }
}

fn env_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes
        .next()
        .is_some_and(|b| b == b'_' || b.is_ascii_alphabetic())
        && bytes.all(|b| b == b'_' || b.is_ascii_alphanumeric())
}

/// An absolute guest path without `.`, `..` or empty names.
fn root_tree_path(path: &str) -> bool {
    path.starts_with('/')
        && path.len() > 1
        && path.len() <= 4096
        && !path.contains('\0')
        && path[1..]
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
        && !["job", "proc", "sys", "dev", "tmp"]
            .contains(&path[1..].split('/').next().unwrap_or_default())
}

fn guest_path(path: &str) -> bool {
    path.starts_with('/')
        && !path.ends_with('/')
        && !path.contains('\0')
        && path
            .split('/')
            .skip(1)
            .all(|p| !p.is_empty() && p != "." && p != "..")
}

fn guest_files(files: &[GuestFile]) -> Result<()> {
    let mut paths = std::collections::BTreeSet::new();
    for f in files {
        f.artifact.check()?;
        if !guest_path(&f.guest_path) || !paths.insert(f.guest_path.as_str()) {
            return Err(Error::Refused(format!(
                "{:?}: a guest path must be absolute, without . or .., and named once",
                f.guest_path
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn pin(path: &str) -> Artifact {
        Artifact {
            path: path.into(),
            version: None,
            sha256: "0".repeat(64),
        }
    }

    pub(crate) fn spec() -> Spec {
        Spec::new(
            Machine {
                cpus: 1,
                memory_mib: 256,
            },
            Root::Image {
                image: pin("/images/base.squashfs"),
                layers: vec![],
                keep_upper: None,
            },
            vec!["/bin/true".into()],
            "/",
            1000,
        )
    }

    #[test]
    fn a_plain_spec_is_valid_and_reads_back_as_written() {
        let s = spec();
        s.validate().unwrap();
        let json = serde_json::to_string(&s).unwrap();
        assert_eq!(serde_json::from_str::<Spec>(&json).unwrap(), s);
        assert!(
            !json.contains("ways_out") && !json.contains("tree"),
            "{json}"
        );
    }

    #[test]
    fn what_fits_no_backend_is_refused() {
        let cases: Vec<fn(&mut Spec)> = vec![
            |s| s.format = "microvm-spec/2".into(),
            |s| s.machine.cpus = 0,
            |s| s.machine.memory_mib = 64,
            |s| s.command.argv.clear(),
            |s| s.command.argv[0].clear(),
            |s| s.command.argv.push("a\0b".into()),
            |s| {
                s.command.env.insert("1X".into(), "v".into());
            },
            |s| {
                s.command.env.insert("A-B".into(), "v".into());
            },
            |s| s.command.cwd = "relative".into(),
            |s| s.command.timeout_ms = 0,
            |s| s.root = Root::Files { files: vec![] },
            |s| {
                s.files = vec![GuestFile {
                    guest_path: "/a/../b".into(),
                    artifact: pin("/f"),
                }]
            },
            |s| {
                let f = GuestFile {
                    guest_path: "/a".into(),
                    artifact: pin("/f"),
                };
                s.files = vec![f.clone(), f];
            },
            |s| {
                s.tree = Some(Tree {
                    at: None,
                    exclude: Vec::new(),
                    input: Some(TreeSource {
                        source: "rel".into(),
                        sha256: "0".repeat(64),
                    }),
                    output: false,
                })
            },
            |s| {
                let p = Port {
                    guest: 80,
                    to: PortTarget::Tcp("127.0.0.1:80".into()),
                };
                s.ways_out.ports = vec![p.clone(), p];
            },
            |s| {
                s.ways_out.ports = vec![Port {
                    guest: 80,
                    to: PortTarget::Unix("rel.sock".into()),
                }]
            },
            |s| {
                if let Root::Image { image, .. } = &mut s.root {
                    image.sha256 = "short".into();
                }
            },
            |s| s.directories = vec!["/job/a/../b".into()],
            |s| s.directories = vec!["/job/a".into(), "/job/a".into()],
            |s| {
                s.ways_out.egress = Some(Egress::default());
                s.ways_out.ports = vec![Port {
                    guest: EGRESS_PORT,
                    to: PortTarget::Tcp("127.0.0.1:1".into()),
                }];
            },
            |s| {
                s.ways_out.egress = Some(Egress {
                    allow: vec![],
                    learn: true,
                });
                if let Root::Image { keep_upper, .. } = &mut s.root {
                    *keep_upper = Some("/layers/new.ext4".into());
                }
            },
            |s| {
                s.ways_out.egress = Some(Egress {
                    allow: vec!["a b:443".into()],
                    learn: false,
                })
            },
        ];
        for (n, change) in cases.into_iter().enumerate() {
            let mut s = spec();
            change(&mut s);
            assert!(matches!(s.validate(), Err(Error::Refused(_))), "case {n}");
        }
    }

    #[test]
    fn an_unknown_field_is_refused() {
        let json = serde_json::to_string(&spec()).unwrap();
        let extra = json.replacen('{', r#"{"network":true,"#, 1);
        assert!(serde_json::from_str::<Spec>(&extra).is_err());
    }

    #[test]
    fn the_contract_example_reads_and_validates() {
        let example: Spec =
            serde_json::from_str(include_str!("../contracts/microvm-spec-1.example.json")).unwrap();
        example.validate().unwrap();
    }
    #[test]
    fn root_tree_paths_and_exclusions_are_checked_before_prepare() {
        for at in [
            "/",
            "/job/tree",
            "/sys/x",
            "/dev/x",
            "/proc/x",
            "/tmp/x",
            "/a/../b",
            "/a//b",
            "relative",
        ] {
            let mut s = spec();
            s.tree = Some(Tree {
                input: None,
                output: true,
                at: Some(at.into()),
                exclude: vec![],
            });
            assert!(s.validate().is_err(), "{at}");
        }
        for pattern in ["", "../x", "a/b", "a*b", "**.log"] {
            let mut s = spec();
            s.tree = Some(Tree {
                input: None,
                output: true,
                at: Some("/workspace".into()),
                exclude: vec![pattern.into()],
            });
            assert!(s.validate().is_err(), "{pattern}");
        }
        let mut s = spec();
        s.tree = Some(Tree {
            input: None,
            output: true,
            at: Some("/workspace".into()),
            exclude: vec!["node_modules".into(), "*.log".into(), ".env.*".into()],
        });
        assert!(s.validate().is_ok());
    }
    #[test]
    fn merge_requires_two_states_and_cannot_execute_an_image_command() {
        let mut ordinary = spec();
        if let Root::Image {
            image,
            layers,
            keep_upper,
        } = &mut ordinary.root
        {
            *layers = vec![image.clone(), image.clone()];
            *keep_upper = Some("/out/state.ext4".into());
        }
        let valid = Spec::merge(ordinary.machine, ordinary.root, 10_000);
        valid.validate().unwrap();
        let changes: Vec<fn(&mut Spec)> = vec![
            |s| s.command.argv = vec!["/bin/sh".into()],
            |s| {
                s.command.env.insert("KEY".into(), "value".into());
            },
            |s| s.directories.push("/workspace".into()),
            |s| {
                if let Root::Image { layers, .. } = &mut s.root {
                    layers.pop();
                }
            },
            |s| {
                if let Root::Image { keep_upper, .. } = &mut s.root {
                    *keep_upper = None;
                }
            },
        ];
        for change in changes {
            let mut bad = valid.clone();
            change(&mut bad);
            assert!(bad.validate().is_err());
        }
    }
}
