//! The strategy every backend implements, and how one is chosen.
//!
//! A caller names the backend; nothing chooses one for it and nothing falls
//! back to another. Before anything is made, [`prepare`] checks the spec
//! ([`Spec::validate`]) and compares what it needs with what the backend
//! says it can do ([`Capabilities::missing`]); a need the backend lacks is
//! refused with every such need named ([`Error::Unsupported`]). Only then
//! does the backend get the spec and a run directory.
//!
//! ```
//! use microvm::backend::BackendId;
//!
//! assert_eq!("libkrun".parse::<BackendId>().unwrap(), BackendId::Libkrun);
//! assert!("auto".parse::<BackendId>().is_err());
//! ```

use std::fmt;
use std::future::Future;
use std::path::Path;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::RunDir;
use crate::error::{Error, Result};
use crate::result::RunResult;
use crate::spec::{Root, Spec};

/// The backends there are. Naming one does not make it available here.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum BackendId {
    /// Firecracker.
    Firecracker,
    /// libkrun.
    Libkrun,
    /// The stand-in of the feature `fake`, for tests; it boots nothing.
    #[cfg(any(test, feature = "fake"))]
    Fake,
}

impl BackendId {
    /// The backend's name, as it is written and parsed.
    pub fn name(self) -> &'static str {
        match self {
            BackendId::Firecracker => "firecracker",
            BackendId::Libkrun => "libkrun",
            #[cfg(any(test, feature = "fake"))]
            BackendId::Fake => "fake",
        }
    }
}

impl fmt::Display for BackendId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

impl FromStr for BackendId {
    type Err = Error;

    /// Exactly a backend's name; there is no `auto` and no default here.
    fn from_str(value: &str) -> Result<Self> {
        match value {
            "firecracker" => Ok(BackendId::Firecracker),
            "libkrun" => Ok(BackendId::Libkrun),
            _ => Err(Error::Refused(format!(
                "unknown backend {value:?}; expected firecracker or libkrun"
            ))),
        }
    }
}

/// The name of a caller's profile: a set of settings it keeps for a
/// backend. 1 to 64 ASCII letters, digits, `-` or `_`, so that it is never a
/// path, a program or an address.
///
/// ```
/// use microvm::backend::ProfileId;
///
/// assert!("agent-local".parse::<ProfileId>().is_ok());
/// assert!("../profile".parse::<ProfileId>().is_err());
/// ```
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(transparent)]
pub struct ProfileId(String);

impl ProfileId {
    /// The name.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for ProfileId {
    type Err = Error;

    fn from_str(value: &str) -> Result<Self> {
        if value.is_empty()
            || value.len() > 64
            || !value
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
        {
            return Err(Error::Refused(
                "a profile is named by 1 to 64 letters, digits, - or _".into(),
            ));
        }
        Ok(ProfileId(value.into()))
    }
}

impl<'de> Deserialize<'de> for ProfileId {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

impl fmt::Display for ProfileId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// What a backend can do on this machine, as it is set up.
///
/// Marked non-exhaustive, so that a new capability is no breaking change: a
/// backend outside this crate starts from [`Capabilities::none`] and sets
/// what it can do.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct Capabilities {
    /// The most processors a VM may have.
    pub max_cpus: u32,
    /// The most memory a VM may have, in MiB.
    pub max_memory_mib: u32,
    /// The longest time limit a command may have, in milliseconds.
    pub max_timeout_ms: u64,
    /// A root file system from an image ([`Root::Image`]).
    pub image_root: bool,
    /// Read-only layers over an image.
    pub layers: bool,
    /// Keeping what the command wrote outside its tree as a layer.
    pub keep_upper: bool,
    /// A root of single files ([`Root::Files`]).
    pub files_root: bool,
    /// Host files copied into the guest beside the root.
    pub guest_files: bool,
    /// A tree copied in.
    pub tree_in: bool,
    /// The tree handed back after the run.
    pub tree_out: bool,
    /// A command run as another user than root.
    pub user: bool,
    /// Ports from the guest to the host.
    pub ports: bool,
    /// Connections from host Unix sockets to guest loopback.
    #[serde(default)]
    pub incoming_ports: bool,
    /// Guest-side merge of state layers.
    #[serde(default)]
    pub merge_layers: bool,
    /// An egress that lets through only the hosts a spec names.
    pub egress: bool,
    /// The most block devices a VM may have: the image, the job drive, the
    /// layers and an upper drive kept. `None` when the backend knows of no
    /// limit below what the guest init takes. libkrun on x86_64 gives its
    /// devices legacy interrupts, of which eight block devices fit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_drives: Option<u32>,
}

impl Capabilities {
    /// Nothing: one processor, 256 MiB, a second, no feature and no limit
    /// on drives. A backend sets what it can do on top of this.
    pub const fn none() -> Capabilities {
        Capabilities {
            max_cpus: 1,
            max_memory_mib: 256,
            max_timeout_ms: 1000,
            image_root: false,
            layers: false,
            keep_upper: false,
            files_root: false,
            guest_files: false,
            tree_in: false,
            tree_out: false,
            user: false,
            ports: false,
            incoming_ports: false,
            merge_layers: false,
            egress: false,
            max_drives: None,
        }
    }
}

/// The block devices a spec's VM gets: the image, the job drive, each layer
/// and an upper drive kept; `None` for a root of single files.
pub fn drives(spec: &Spec) -> Option<u32> {
    match &spec.root {
        Root::Image {
            layers, keep_upper, ..
        } => Some(
            2 + u32::try_from(layers.len()).unwrap_or(u32::MAX) + u32::from(keep_upper.is_some()),
        ),
        Root::Files { .. } => None,
    }
}

/// One thing a spec needs that a backend may lack.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Need {
    /// This many processors.
    Cpus(u32),
    /// This much memory, in MiB.
    MemoryMib(u32),
    /// This time limit, in milliseconds.
    TimeoutMs(u64),
    /// A root file system from an image.
    ImageRoot,
    /// Layers over the image.
    Layers,
    /// The upper layer kept.
    KeepUpper,
    /// A root of single files.
    FilesRoot,
    /// Host files copied in beside the root.
    GuestFiles,
    /// A tree copied in.
    TreeIn,
    /// The tree handed back.
    TreeOut,
    /// A user other than root.
    User,
    /// Ports to the host.
    Ports,
    /// Host connections to guest loopback.
    IncomingPorts,
    /// Merge of state layers in the guest.
    MergeLayers,
    /// An egress.
    Egress,
    /// This many block devices.
    Drives(u32),
}

impl fmt::Display for Need {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Need::Cpus(n) => write!(f, "{n} processors"),
            Need::MemoryMib(n) => write!(f, "{n} MiB of memory"),
            Need::TimeoutMs(n) => write!(f, "a time limit of {n} ms"),
            Need::ImageRoot => f.write_str("a root file system from an image"),
            Need::Layers => f.write_str("layers over the image"),
            Need::KeepUpper => f.write_str("keeping the upper layer"),
            Need::FilesRoot => f.write_str("a root of single files"),
            Need::GuestFiles => f.write_str("host files copied into the guest"),
            Need::TreeIn => f.write_str("a tree copied in"),
            Need::TreeOut => f.write_str("the tree handed back"),
            Need::User => f.write_str("a user other than root"),
            Need::Ports => f.write_str("ports to the host"),
            Need::IncomingPorts => f.write_str("ports from the host to guest loopback"),
            Need::MergeLayers => f.write_str("merging state layers in the guest"),
            Need::Egress => f.write_str("an egress"),
            Need::Drives(n) => write!(
                f,
                "{n} block devices (the image, the job drive, the layers and an upper drive)"
            ),
        }
    }
}

impl Capabilities {
    /// What `spec` needs that these capabilities lack, in the order of
    /// [`Need`]; empty when the backend can run it.
    pub fn missing(&self, spec: &Spec) -> Vec<Need> {
        let mut needs = Vec::new();
        let m = spec.machine;
        if m.cpus > self.max_cpus {
            needs.push(Need::Cpus(m.cpus));
        }
        if m.memory_mib > self.max_memory_mib {
            needs.push(Need::MemoryMib(m.memory_mib));
        }
        if spec.command.timeout_ms > self.max_timeout_ms {
            needs.push(Need::TimeoutMs(spec.command.timeout_ms));
        }
        match &spec.root {
            Root::Image {
                layers, keep_upper, ..
            } => {
                if !self.image_root {
                    needs.push(Need::ImageRoot);
                }
                if !layers.is_empty() && !self.layers {
                    needs.push(Need::Layers);
                }
                if keep_upper.is_some() && !self.keep_upper {
                    needs.push(Need::KeepUpper);
                }
            }
            Root::Files { .. } => {
                if !self.files_root {
                    needs.push(Need::FilesRoot);
                }
            }
        }
        if (!spec.files.is_empty() || !spec.directories.is_empty()) && !self.guest_files {
            needs.push(Need::GuestFiles);
        }
        if let Some(tree) = &spec.tree {
            if tree.input.is_some() && !self.tree_in {
                needs.push(Need::TreeIn);
            }
            if tree.output && !self.tree_out {
                needs.push(Need::TreeOut);
            }
        }
        if spec.command.user.is_some() && !self.user {
            needs.push(Need::User);
        }
        if !spec.ways_out.ports.is_empty() && !self.ports {
            needs.push(Need::Ports);
        }
        if !spec.ways_in.is_empty() && !self.incoming_ports {
            needs.push(Need::IncomingPorts);
        }
        if spec.kind == crate::spec::RunKind::Merge && !self.merge_layers {
            needs.push(Need::MergeLayers);
        }
        if spec.ways_out.egress.is_some() && !self.egress {
            needs.push(Need::Egress);
        }
        if let (Some(max), Some(n)) = (self.max_drives, drives(spec))
            && n > max
        {
            needs.push(Need::Drives(n));
        }
        needs
    }
}

/// A backend: it says what it can do, and prepares a run of a spec it was
/// checked to be able to run.
///
/// Callers go through [`prepare`], which does the checks every backend
/// relies on; an implementation's [`Backend::prepare`] may assume them.
pub trait Backend {
    /// A run made ready by this backend.
    type Prepared: Prepared;

    /// Which backend it is.
    fn id(&self) -> BackendId;

    /// What it can do, as it is set up on this machine.
    fn capabilities(&self) -> Capabilities;

    /// Checks the pinned files and freezes the inputs into `dir`; starts no
    /// VM. `spec` is valid and within [`Backend::capabilities`].
    fn prepare(
        &self,
        spec: Spec,
        dir: RunDir,
    ) -> impl Future<Output = Result<Self::Prepared>> + Send;
}

/// Independent requests to stop cleanly or cancel immediately.
/// Cancellation wins when both requests are ready. Dropping a request's
/// sender must not complete its future unless that is the caller's intent.
pub struct Control<S, C> {
    /// Ask the init to terminate the command, flush and unmount its state.
    pub stop: S,
    /// Kill the VM immediately; never publish its upper layer.
    pub cancel: C,
}

/// A run made ready, consumed by running it once.
pub trait Prepared: Send + Sized {
    /// Runs with cancellation only, preserving the original API.
    fn run(
        self,
        cancel: impl Future<Output = ()> + Send,
    ) -> impl Future<Output = Result<RunResult>> + Send {
        self.run_control(Control {
            stop: std::future::pending(),
            cancel,
        })
    }

    /// Runs with independent stop and cancel requests. A stop has a bounded
    /// grace period; a guest that does not complete it is killed, never
    /// reported as stopped. The result is written to the run directory.
    fn run_control(
        self,
        control: Control<impl Future<Output = ()> + Send, impl Future<Output = ()> + Send>,
    ) -> impl Future<Output = Result<RunResult>> + Send;
}

/// Prepares a run of `spec` on `backend` in the run directory `dir`: checks
/// the spec and the backend's capabilities first, and makes the directory
/// only when both pass, so a refused run leaves nothing behind.
pub async fn prepare<B: Backend + Sync>(
    backend: &B,
    spec: Spec,
    dir: &Path,
) -> Result<B::Prepared> {
    spec.validate()?;
    let needs = backend.capabilities().missing(&spec);
    if !needs.is_empty() {
        return Err(Error::Unsupported {
            backend: backend.id(),
            needs,
        });
    }
    let dir = RunDir::create(dir)?;
    backend.prepare(spec, dir).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spec::tests::spec;
    use crate::spec::{Port, PortTarget, Tree, User};

    const NOTHING: Capabilities = Capabilities::none();

    #[test]
    fn names_parse_strictly_and_never_fall_back() {
        for id in [BackendId::Firecracker, BackendId::Libkrun] {
            assert_eq!(id.name().parse::<BackendId>().unwrap(), id);
            assert_eq!(serde_json::to_string(&id).unwrap(), format!("\"{id}\""));
        }
        for name in ["", "auto", "Firecracker", "fake", "krun"] {
            assert!(name.parse::<BackendId>().is_err(), "{name}");
        }
    }

    #[test]
    fn a_profile_name_is_never_a_path() {
        for good in ["firecracker-compat", "a", "A_1", &"x".repeat(64)] {
            assert!(good.parse::<ProfileId>().is_ok(), "{good}");
        }
        for bad in ["", "../profile", "/profile", "a b", "a.b", &"x".repeat(65)] {
            assert!(bad.parse::<ProfileId>().is_err(), "{bad}");
        }
        assert!(serde_json::from_str::<ProfileId>("\"a/b\"").is_err());
    }

    #[test]
    fn every_missing_need_is_named() {
        let mut s = spec();
        assert_eq!(NOTHING.missing(&s), [Need::ImageRoot]);
        s.machine.cpus = 2;
        s.command.timeout_ms = 2000;
        s.command.user = Some(User { uid: 1, gid: 1 });
        s.tree = Some(Tree {
            at: None,
            exclude: Vec::new(),
            input: None,
            output: true,
        });
        s.ways_out.ports.push(Port {
            guest: 80,
            to: PortTarget::Tcp("127.0.0.1:80".into()),
        });
        assert_eq!(
            NOTHING.missing(&s),
            [
                Need::Cpus(2),
                Need::TimeoutMs(2000),
                Need::ImageRoot,
                Need::TreeOut,
                Need::User,
                Need::Ports
            ]
        );
        let all = Capabilities {
            max_cpus: 2,
            max_timeout_ms: 2000,
            image_root: true,
            tree_out: true,
            user: true,
            ports: true,
            ..NOTHING
        };
        assert!(all.missing(&s).is_empty());
    }

    #[test]
    fn too_many_drives_are_refused_before_anything_starts() {
        let mut s = spec();
        let pin = |n: u8| crate::Artifact {
            path: format!("/layers/{n}").into(),
            version: None,
            sha256: "0".repeat(64),
        };
        if let Root::Image {
            layers, keep_upper, ..
        } = &mut s.root
        {
            layers.extend((0..6).map(pin));
            *keep_upper = Some("/state/upper".into());
        }
        assert_eq!(drives(&s), Some(9));
        let eight = Capabilities {
            image_root: true,
            layers: true,
            keep_upper: true,
            max_drives: Some(8),
            ..NOTHING
        };
        assert_eq!(eight.missing(&s), [Need::Drives(9)]);
        assert!(Need::Drives(9).to_string().starts_with("9 block devices"));
        let unbounded = Capabilities {
            max_drives: None,
            ..eight
        };
        assert!(unbounded.missing(&s).is_empty());
        if let Root::Image { layers, .. } = &mut s.root {
            layers.pop();
        }
        assert!(eight.missing(&s).is_empty());
        // Older records without the field read as no known limit.
        let mut json = serde_json::to_value(eight).unwrap();
        json.as_object_mut().unwrap().remove("max_drives");
        let read: Capabilities = serde_json::from_value(json).unwrap();
        assert_eq!(read.max_drives, None);
    }
}
