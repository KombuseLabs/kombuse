//! The libkrun worker: one process per VM, between the supervisor (the
//! libkrun backend) and libkrun, which takes the process over when the VM
//! starts (`krun_start_enter` never returns while the VM runs).
//!
//! The supervisor writes a [`Config`] (`microvm-krun-worker/1`) into the run
//! directory and starts `microvm-krun-worker <config>` there, with an empty
//! environment, its standard input a pipe that only closes when the
//! supervisor is gone, and its output going to a log. The worker, in order:
//!
//! 1. reads the configuration, and refuses anything but an empty
//!    environment;
//! 2. closes every descriptor beyond the three streams and those the
//!    configuration names (console ports, writable descriptors);
//! 3. limits its core dumps and the size of the files it writes, refuses
//!    a parent that is not the expected supervisor, and on Linux dies with
//!    it (`PR_SET_PDEATHSIG`) and forbids gaining privileges
//!    (`PR_SET_NO_NEW_PRIVS`); macOS has neither call, and there step 8
//!    alone ends a worker whose supervisor is gone;
//! 4. opens the library, the kernel and the initramfs once each as regular
//!    files and hashes those descriptors against their pins;
//! 5. loads the library by its descriptor with `dlopen` and finds every
//!    function it calls;
//! 6. creates the console file, which must be new;
//! 7. when confined: limits its memory, descriptors and processor time,
//!    restricts itself with Landlock (ABI 6 or newer: only the named files,
//!    `/dev/kvm`, no TCP, no abstract sockets, no signals out) and a syscall
//!    filter, then proves it with negative probes (the module `confine`,
//!    on Linux x86_64). On macOS it limits its address space and
//!    descriptors, applies a Seatbelt profile that denies everything but
//!    the named files, and proves that with probes of its own (the module
//!    `seatbelt`, which says what it does not give). Anywhere else a
//!    worker told to confine itself exits with [`exit::CONFINE`] and
//!    starts nothing;
//! 8. watches its standard input in a thread: when it closes, the worker
//!    exits;
//! 9. checks the library's optional features against the configuration,
//!    builds the VM (processors, memory, no implicit vsock or console, the
//!    serial console, console ports, disks, kernel, initramfs, command
//!    line) and starts it.
//!
//! Its exit status says where it stopped ([`exit`]); a guest's own status
//! is never among them.
//!
//! On macOS the Hypervisor framework makes a VM only for a program signed
//! with the entitlement `com.apple.security.hypervisor`
//! (`macos/hypervisor.entitlements` of this package; an ad hoc signature
//! is enough on the machine that built it): `codesign --force --sign -
//! --entitlements macos/hypervisor.entitlements microvm-krun-worker`.
//! Without it `krun_start_enter` returns and the worker says so.

use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub mod confine;
#[cfg(target_os = "macos")]
pub mod seatbelt;

/// A pinned file: an absolute path and the SHA-256 of the whole file. The
/// same JSON as `microvm::Artifact` of the `kombuse-microvm` package, kept
/// here so that the worker depends on nothing but libc, serde and sha2.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Artifact {
    /// An absolute local path without symbolic links.
    pub path: PathBuf,
    /// The build or release; absent when nobody recorded one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// The SHA-256 of the whole file, lower-case hex.
    pub sha256: String,
}

/// The SHA-256 of the file at `path`, lower-case hex.
pub fn sha256_file(path: &Path) -> io::Result<String> {
    sha256_reader(std::fs::File::open(path)?)
}

/// The SHA-256 of everything `source` yields, lower-case hex.
pub fn sha256_reader(mut source: impl io::Read) -> io::Result<String> {
    let mut hash = Sha256::new();
    let mut buffer = vec![0; 1 << 16];
    loop {
        let read = source.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hash.update(&buffer[..read]);
    }
    Ok(format!("{:x}", hash.finalize()))
}

/// The format of a worker's configuration.
pub const FORMAT: &str = "microvm-krun-worker/1";

/// The largest configuration the worker reads.
pub const MAX_CONFIG: usize = 64 * 1024;

/// What the worker's exit status says. Each is where it stopped; libkrun
/// itself ends the process with the guest's own way of ending, which the
/// supervisor reads from the guest, never from this status.
pub mod exit {
    /// The library could not be loaded, or lacks a function.
    pub const LOAD: i32 = 120;
    /// A libkrun call refused.
    pub const KRUN: i32 = 121;
    /// The command line, the environment, the configuration, a pin or the
    /// setup of the process.
    pub const SETUP: i32 = 122;
    /// `krun_start_enter` returned: the VM did not run to its end.
    pub const RETURNED: i32 = 123;
    /// Confinement could not be applied, or a probe got through.
    pub const CONFINE: i32 = 124;
    /// The supervisor is gone, or is not the expected parent.
    pub const ORPHANED: i32 = 125;
}

/// The worker's configuration, `microvm-krun-worker/1`.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// [`FORMAT`].
    pub format: String,
    /// The libkrun shared library.
    pub library: Artifact,
    /// The guest kernel.
    pub kernel: Artifact,
    /// How the kernel file is laid out.
    pub kernel_format: KernelFormat,
    /// The initramfs with the guest init.
    pub initramfs: Artifact,
    /// The kernel's command line, whole; the supervisor composes it.
    pub cmdline: String,
    /// Processors, 1 to 255.
    pub cpus: u8,
    /// Memory in MiB.
    pub memory_mib: u32,
    /// The serial console's file, which the worker creates; must not exist.
    pub console: PathBuf,
    /// Block devices, in order.
    #[serde(default)]
    pub disks: Vec<Disk>,
    /// Named ports of one multi-port virtio console, each on a descriptor
    /// the supervisor passes.
    #[serde(default)]
    pub ports: Vec<ConsolePort>,
    /// The library's optional features (libkrun's `KRUN_FEATURE_*`
    /// numbers) that must be present; every other one must be absent, so a
    /// library built with more than is needed is refused.
    #[serde(default)]
    pub features: Vec<u64>,
    /// The supervisor's process id; the worker refuses another parent.
    pub supervisor_pid: u32,
    /// Resource limits.
    pub limits: Limits,
    /// Confinement; absent: none, which only tests and probes use.
    #[serde(default)]
    pub confine: Option<Confine>,
}

/// How a kernel file is laid out.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum KernelFormat {
    /// An ELF `vmlinux`.
    Elf,
    /// A raw image.
    Raw,
}

/// A block device.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Disk {
    /// Its id, as the guest finds it.
    pub id: String,
    /// Its file; or `/proc/self/fd/<n>` for a descriptor the supervisor
    /// passes.
    pub path: PathBuf,
    /// Whether the guest may only read it.
    pub read_only: bool,
}

/// A named port of the virtio console, read and written on one descriptor.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ConsolePort {
    /// Its name, as the guest finds it.
    pub name: String,
    /// The descriptor the supervisor passes, 3 or more.
    pub fd: i32,
}

/// Resource limits of the worker, and so of the VM.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Limits {
    /// The largest file the process may write.
    pub file_bytes: u64,
    /// The address space, when confined.
    pub address_space_bytes: u64,
    /// Processor time in seconds, when confined.
    pub cpu_seconds: u64,
    /// Open descriptors, when confined.
    pub descriptors: u64,
}

/// What a confined worker may still reach.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Confine {
    /// Files it may read, beyond the library, kernel and initramfs.
    #[serde(default)]
    pub read: Vec<PathBuf>,
    /// Files it may read and write.
    #[serde(default)]
    pub write: Vec<PathBuf>,
    /// Descriptors of files it may read and write, the file itself rather
    /// than a path to it.
    #[serde(default)]
    pub write_fds: Vec<i32>,
    /// A file of the run directory the worker must not open: the probes try,
    /// and fail closed if they can.
    pub canary: PathBuf,
    /// A file it may read but must not write: the probes try to write it.
    pub read_only_probe: PathBuf,
}

impl Config {
    /// The configuration from its JSON, checked: the format, at least one
    /// processor, descriptors that are not the standard streams.
    pub fn from_json(bytes: &[u8]) -> Result<Config, String> {
        let config: Config = serde_json::from_slice(bytes).map_err(|err| err.to_string())?;
        if config.format != FORMAT {
            return Err(format!("format {:?}, not {FORMAT}", config.format));
        }
        if config.cpus == 0 || config.memory_mib == 0 {
            return Err("a VM has a processor and memory".into());
        }
        let fds = config.ports.iter().map(|port| port.fd).chain(
            config
                .confine
                .iter()
                .flat_map(|c| c.write_fds.iter().copied()),
        );
        for fd in fds {
            if fd < 3 {
                return Err(format!("descriptor {fd} is a standard stream"));
            }
        }
        if config.cmdline.contains('\0') || config.cmdline.len() > 2048 {
            return Err("the command line holds a NUL or is over 2048 bytes".into());
        }
        Ok(config)
    }

    /// The descriptors beyond the standard streams the worker keeps open.
    pub fn kept_fds(&self) -> Vec<i32> {
        let mut fds: Vec<i32> = self
            .ports
            .iter()
            .map(|port| port.fd)
            .chain(
                self.confine
                    .iter()
                    .flat_map(|c| c.write_fds.iter().copied()),
            )
            .collect();
        fds.sort_unstable();
        fds.dedup();
        fds
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> Config {
        let pin = |path: &str| Artifact {
            path: path.into(),
            version: None,
            sha256: "0".repeat(64),
        };
        Config {
            format: FORMAT.into(),
            library: pin("/krun/libkrun.so"),
            kernel: pin("/krun/vmlinux"),
            kernel_format: KernelFormat::Elf,
            initramfs: pin("/krun/initramfs.cpio"),
            cmdline: "console=ttyS0 rdinit=/init".into(),
            cpus: 1,
            memory_mib: 256,
            console: "console.log".into(),
            disks: vec![],
            ports: vec![ConsolePort {
                name: "model".into(),
                fd: 4,
            }],
            features: vec![1],
            supervisor_pid: 1,
            limits: Limits {
                file_bytes: 1 << 20,
                address_space_bytes: 1 << 31,
                cpu_seconds: 120,
                descriptors: 128,
            },
            confine: Some(Confine {
                read: vec![],
                write: vec![],
                write_fds: vec![3, 4],
                canary: "denied-canary".into(),
                read_only_probe: "input.raw".into(),
            }),
        }
    }

    #[test]
    fn a_configuration_reads_back_and_names_the_descriptors_it_keeps() {
        let c = config();
        let json = serde_json::to_vec(&c).unwrap();
        assert_eq!(Config::from_json(&json).unwrap(), c);
        assert_eq!(c.kept_fds(), [3, 4]);
    }

    #[test]
    fn a_standard_stream_another_format_or_an_unknown_key_is_refused() {
        let mut c = config();
        c.ports[0].fd = 2;
        assert!(Config::from_json(&serde_json::to_vec(&c).unwrap()).is_err());
        let mut c = config();
        c.format = "microvm-krun-worker/2".into();
        assert!(Config::from_json(&serde_json::to_vec(&c).unwrap()).is_err());
        let json = serde_json::to_string(&config())
            .unwrap()
            .replacen('{', r#"{"net":true,"#, 1);
        assert!(Config::from_json(json.as_bytes()).is_err());
    }

    #[test]
    fn sha256_reader_matches_sha256_file_and_rewound_descriptor_keeps_pinned_bytes() {
        use std::io::{Read as _, Seek as _};
        let dir =
            std::env::temp_dir().join(format!("microvm-worker-pin-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("pinned.bin");
        std::fs::write(&path, b"pinned-bytes").unwrap();
        let mut file = std::fs::File::open(&path).unwrap();
        let expected = sha256_file(&path).unwrap();
        assert_eq!(sha256_reader(&mut file).unwrap(), expected);
        // Replacing the path (unlink + recreate / rename) after opening does
        // not change the opened descriptor.
        std::fs::remove_file(&path).unwrap();
        std::fs::write(&path, b"swapped-bytes").unwrap();
        file.rewind().unwrap();
        let mut read_back = Vec::new();
        file.read_to_end(&mut read_back).unwrap();
        assert_eq!(read_back, b"pinned-bytes");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
