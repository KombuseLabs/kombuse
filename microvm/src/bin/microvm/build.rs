//! `microvm build`: what a backend boots, built from source and pinned.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context as _, Result, bail, ensure};
use microvm::initramfs::{Entry, newc};
use microvm::{Artifact, hash};
use serde_json::{Value, json};

/// A guest's architecture: what the init is built for and the kernel
/// configured for. A VM runs on the processor of its host, so a guest has
/// the architecture of the machine that runs it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum Arch {
    /// x86_64, on Linux with KVM.
    #[value(name = "x86_64")]
    X86_64,
    /// aarch64 (arm64): Apple Silicon, and Linux on arm64.
    #[value(name = "aarch64")]
    Aarch64,
}

impl Arch {
    /// The architecture of this machine, when a guest can have it.
    pub fn host() -> Option<Arch> {
        match std::env::consts::ARCH {
            "x86_64" => Some(Arch::X86_64),
            "aarch64" => Some(Arch::Aarch64),
            _ => None,
        }
    }

    /// `x86_64` or `aarch64`.
    pub fn name(self) -> &'static str {
        match self {
            Arch::X86_64 => "x86_64",
            Arch::Aarch64 => "aarch64",
        }
    }

    /// The target the guest programs are built for.
    pub fn target(self) -> &'static str {
        match self {
            Arch::X86_64 => "x86_64-unknown-linux-musl",
            Arch::Aarch64 => "aarch64-unknown-linux-musl",
        }
    }

    /// The configuration fragment of the libkrun guest kernel.
    pub fn kernel_fragment(self) -> &'static str {
        match self {
            Arch::X86_64 => include_str!("../../../kernel/x86_64.config"),
            Arch::Aarch64 => include_str!("../../../kernel/aarch64.config"),
        }
    }

    /// The ELF machine of a program for it.
    fn elf_machine(self) -> u16 {
        match self {
            Arch::X86_64 => 62,
            Arch::Aarch64 => 183,
        }
    }

    /// What the kernel's own build calls the architecture (`ARCH=`).
    fn kernel_arch(self) -> &'static str {
        match self {
            Arch::X86_64 => "x86",
            Arch::Aarch64 => "arm64",
        }
    }

    /// The make target of the kernel libkrun boots, and the file it makes
    /// in the build directory: an ELF `vmlinux` on x86_64, the raw `Image`
    /// on aarch64.
    fn kernel_file(self) -> (&'static str, &'static str) {
        match self {
            Arch::X86_64 => ("vmlinux", "vmlinux"),
            Arch::Aarch64 => ("Image", "arch/arm64/boot/Image"),
        }
    }
}

/// The guest architecture a command line did not name: this machine's.
pub fn host_arch() -> Result<Arch> {
    Arch::host().with_context(|| {
        format!(
            "no guest is built for {}: name one with --arch",
            std::env::consts::ARCH
        )
    })
}

/// The format of `build.json`.
pub const BUILD_FORMAT: &str = "microvm-build/1";

/// The Linux source `build kernel` takes, by its SHA-256: 6.1.155 from
/// kernel.org.
pub const LINUX_SOURCE: (&str, &str) = (
    "https://cdn.kernel.org/pub/linux/kernel/v6.x/linux-6.1.155.tar.xz",
    "c29387aeee085fbcbd91236224b9df805063bac43615e75cea2c6b29604a5c73",
);

/// The e2fsprogs source `build e2fsprogs` takes, by its SHA-256: 1.47.4
/// from kernel.org, as the release's `sha256sums.asc` names it (signed by
/// kernel.org's checksum autosigner, B8868C80BA62A1FFFAF5FDA9632D3A06589DA6B1).
pub const E2FSPROGS_SOURCE: (&str, &str) = (
    "https://cdn.kernel.org/pub/linux/kernel/people/tytso/e2fsprogs/v1.47.4/e2fsprogs-1.47.4.tar.xz",
    "fd5bf388cbdbe006a3d3b318d983b2948382440acc85a87f1e7d108653e8db0b",
);

/// The e2fsprogs version of [`E2FSPROGS_SOURCE`].
const E2FSPROGS_VERSION: &str = "1.47.4";

/// What `build e2fsprogs` configures: its own uuid and blkid libraries
/// (macOS has no blkid), linked into the programs, and nothing the drives
/// do not use.
const E2FSPROGS_CONFIGURE: &[&str] = &[
    "--disable-nls",
    "--disable-fuse2fs",
    "--disable-imager",
    "--disable-defrag",
    "--disable-uuidd",
    "--disable-tdb",
    "--disable-backtrace",
    "--enable-libuuid",
    "--enable-libblkid",
    "--without-libarchive",
];

/// The programs `build e2fsprogs` keeps, by where the build leaves them.
const E2FSPROGS_PROGRAMS: [(&str, &str); 4] = [
    ("mke2fs", "misc/mke2fs"),
    ("e2fsck", "e2fsck/e2fsck"),
    ("debugfs", "debugfs/debugfs"),
    ("resize2fs", "resize/resize2fs"),
];

/// The largest init `build initramfs` takes.
const MAX_INIT: usize = 64 << 20;

/// The microvm workspace this program was built from. A copy installed
/// from crates.io has no `guest/` beside it; `--source` then names a
/// checkout of the source.
pub fn own_source() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).to_path_buf()
}

/// `build init`: builds `microvm-init` and `probe` into the new directory
/// `out`, and returns `build.json`, which is also written there. Nothing is
/// left in `out` when it fails.
pub fn init(source: &Path, out: &Path, arch: Arch) -> Result<Value> {
    ensure!(
        source.join("guest/Cargo.toml").is_file(),
        "{} is not a microvm workspace: it has no guest/Cargo.toml",
        source.display()
    );
    std::fs::create_dir(out).with_context(|| format!("{}: must not exist", out.display()))?;
    let made = build_init(source, out, arch);
    if made.is_err() {
        let _ = std::fs::remove_dir_all(out);
    }
    made
}

fn build_init(source: &Path, out: &Path, arch: Arch) -> Result<Value> {
    let target = arch.target();
    let out = std::path::absolute(out)?;
    let target_dir = source.join("target").join("guest");
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let mut command = Command::new(cargo);
    command
        .args(["build", "--release", "--locked", "--offline"])
        .args([
            "--package",
            "kombuse-microvm-guest",
            "--bin",
            "microvm-init",
            "--example",
            "probe",
        ])
        .args(["--target", target])
        .arg("--manifest-path")
        .arg(source.join("Cargo.toml"))
        .arg("--target-dir")
        .arg(&target_dir);
    // A Linux machine links its own architecture's musl programs with its C
    // compiler. Any other machine (macOS, or Linux building for the other
    // architecture) has no such linker: the toolchain's own, which links
    // for every target, takes its place.
    if !(cfg!(target_os = "linux") && Arch::host() == Some(arch)) {
        command.args(["--config", &format!("target.{target}.linker=\"rust-lld\"")]);
    }
    // The caller's flags and wrappers are for its own build, not this one.
    for name in [
        "RUSTFLAGS",
        "CARGO_ENCODED_RUSTFLAGS",
        "RUSTC_WRAPPER",
        "RUSTC_WORKSPACE_WRAPPER",
        "CARGO_TARGET_DIR",
        "CARGO_BUILD_TARGET",
    ] {
        command.env_remove(name);
    }
    let output = command.output().context("cannot run cargo")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let last = stderr.lines().rev().find(|line| !line.trim().is_empty());
        bail!(
            "cargo build for {target} failed: {}{}",
            last.unwrap_or("no message"),
            if stderr.contains(target) && stderr.contains("target may not be installed") {
                format!(" (rustup target add {target})")
            } else {
                String::new()
            }
        );
    }
    let release = target_dir.join(target).join("release");
    let version = format!("microvm-guest {} {target}", env!("CARGO_PKG_VERSION"));
    let mut files = serde_json::Map::new();
    for (from, name) in [
        ("microvm-init", "microvm-init"),
        ("examples/probe", "probe"),
    ] {
        let bytes = std::fs::read(release.join(from)).with_context(|| format!("read {from}"))?;
        ensure!(is_static_elf(&bytes), "{from} is not a static ELF program");
        ensure!(
            bytes.get(18..20) == Some(&arch.elf_machine().to_le_bytes()[..]),
            "{from} is not a program for {}",
            arch.name()
        );
        let path = out.join(name);
        microvm::file::write_new(&path, &bytes, 0o755)?;
        let artifact = Artifact {
            path,
            version: Some(version.clone()),
            sha256: hash::sha256_bytes(&bytes),
        };
        files.insert(name.into(), serde_json::to_value(artifact)?);
    }
    let build = json!({
        "format": BUILD_FORMAT,
        "built": "init",
        "target": target,
        "rustc": rustc_version(),
        "files": files,
    });
    let mut text = serde_json::to_vec_pretty(&build)?;
    text.push(b'\n');
    microvm::file::write_new(&out.join("build.json"), &text, 0o644)?;
    Ok(build)
}

/// `build initramfs`: packs `init` as `/init` into a new archive at `out`
/// and returns the archive pinned, with the init's own SHA-256.
pub fn initramfs(init: &Path, out: &Path) -> Result<Value> {
    let init = std::fs::canonicalize(init).with_context(|| format!("{}", init.display()))?;
    let bytes = microvm::file::read_regular(&init, MAX_INIT, microvm::file::Links::Any)?;
    ensure!(
        is_static_elf(&bytes),
        "{} is not a static ELF program",
        init.display()
    );
    let archive = newc(&[Entry {
        name: "init",
        mode: 0o100_755,
        data: &bytes,
    }]);
    let out = std::path::absolute(out)?;
    microvm::file::write_new(&out, &archive, 0o444)?;
    Ok(json!({
        "initramfs": Artifact {
            path: out,
            version: None,
            sha256: hash::sha256_bytes(&archive),
        },
        "init_sha256": hash::sha256_bytes(&bytes),
    }))
}

/// Whether `bytes` are a 64-bit little-endian ELF program that names no
/// loader (no `PT_INTERP`): one that runs as the first program of a guest
/// with nothing else in it.
pub fn is_static_elf(bytes: &[u8]) -> bool {
    const PT_INTERP: u32 = 3;
    let u16_at = |at: usize| {
        bytes
            .get(at..at + 2)
            .map(|b| u16::from_le_bytes([b[0], b[1]]))
    };
    let u32_at = |at: usize| {
        bytes
            .get(at..at + 4)
            .map(|b| u32::from_le_bytes(b.try_into().unwrap()))
    };
    let u64_at = |at: usize| {
        bytes
            .get(at..at + 8)
            .map(|b| u64::from_le_bytes(b.try_into().unwrap()))
    };
    if bytes.get(..6) != Some(b"\x7fELF\x02\x01") {
        return false;
    }
    let (Some(phoff), Some(size), Some(count)) = (u64_at(0x20), u16_at(0x36), u16_at(0x38)) else {
        return false;
    };
    (0..usize::from(count)).all(|n| {
        let at = usize::try_from(phoff)
            .unwrap_or(usize::MAX)
            .saturating_add(n * usize::from(size));
        u32_at(at).is_some_and(|kind| kind != PT_INTERP)
    })
}

/// `build kernel`: Linux from the pinned source archive `source`, with
/// `make allnoconfig` and the fragment of `arch`
/// ([`Arch::kernel_fragment`]), into the new directory `out`; every option
/// the fragment sets must be set in the result. `tools` is a prefix
/// (`<tools>/usr/bin`) for flex, bison and m4 when the machine has none.
/// Returns `build.json`, also written there.
///
/// The kernel's own build runs on Linux: on another machine this refuses,
/// and the command is run in a Linux container or VM instead. For the
/// architecture the machine does not have itself, the caller's
/// `CROSS_COMPILE` names the compiler, as the kernel's build takes it.
pub fn kernel(
    source: &Path,
    out: &Path,
    tools: Option<&Path>,
    jobs: usize,
    arch: Arch,
) -> Result<Value> {
    let actual = hash::sha256_file(source).with_context(|| source.display().to_string())?;
    ensure!(
        actual == LINUX_SOURCE.1,
        "{} has SHA-256 {actual}, not the pinned {} ({})",
        source.display(),
        LINUX_SOURCE.1,
        LINUX_SOURCE.0
    );
    ensure!(
        cfg!(target_os = "linux"),
        "the kernel is built on Linux, not on {}: run `microvm build kernel` in a Linux container or VM",
        std::env::consts::OS
    );
    std::fs::create_dir(out).with_context(|| format!("{}: must not exist", out.display()))?;
    let made = build_kernel(source, out, tools, jobs, arch);
    if made.is_err() {
        let _ = std::fs::remove_dir_all(out);
    }
    made
}

fn build_kernel(
    source: &Path,
    out: &Path,
    tools: Option<&Path>,
    jobs: usize,
    arch: Arch,
) -> Result<Value> {
    let fragment_text = arch.kernel_fragment();
    let (make_target, kernel_file) = arch.kernel_file();
    let out = std::path::absolute(out)?;
    let log_path = out.join("build.log");
    let log = std::fs::File::create(&log_path)?;
    let run = |command: &mut Command, what: &str| -> Result<()> {
        let status = command
            .stdout(log.try_clone()?)
            .stderr(log.try_clone()?)
            .status()
            .with_context(|| format!("cannot run {what}"))?;
        ensure!(
            status.success(),
            "{what} failed ({status}); {} says why",
            log_path.display()
        );
        Ok(())
    };
    run(
        Command::new("tar")
            .arg("-xJf")
            .arg(source)
            .arg("-C")
            .arg(&out),
        "tar",
    )?;
    let fragment = out.join(format!("{}.config", arch.name()));
    std::fs::write(&fragment, fragment_text)?;
    let tree = out.join("linux-6.1.155");
    let build = out.join("build");
    // The tools are this machine's programs, whatever the guest's
    // architecture.
    let tools_lib = format!("usr/lib/{}-linux-gnu", std::env::consts::ARCH);
    let make = |target: &[&str]| {
        let mut command = Command::new("make");
        command
            .arg("-C")
            .arg(&tree)
            .arg(format!("O={}", build.display()))
            .arg(format!("ARCH={}", arch.kernel_arch()))
            .args(target)
            .env("KCONFIG_ALLCONFIG", &fragment)
            .env("KBUILD_BUILD_TIMESTAMP", "2026-11-16 00:00:00 UTC")
            .env("KBUILD_BUILD_USER", "microvm")
            .env("KBUILD_BUILD_HOST", "build")
            .env("KBUILD_BUILD_VERSION", "1");
        if let Some(tools) = tools {
            let bin = tools.join("usr/bin");
            let path = std::env::var_os("PATH").unwrap_or_default();
            let mut paths = vec![bin.clone()];
            paths.extend(std::env::split_paths(&path));
            command
                .env("PATH", std::env::join_paths(paths).unwrap_or_default())
                .env("M4", bin.join("m4"))
                .env("BISON_PKGDATADIR", tools.join("usr/share/bison"))
                .env("CPATH", tools.join("usr/include"))
                .env("LIBRARY_PATH", tools.join(&tools_lib))
                .env("LD_LIBRARY_PATH", tools.join(&tools_lib));
        }
        command
    };
    run(&mut make(&["allnoconfig"]), "make allnoconfig")?;
    run(
        &mut make(&[&format!("-j{jobs}"), make_target]),
        &format!("make {make_target}"),
    )?;
    let config = std::fs::read_to_string(build.join(".config"))?;
    let missing = missing_options(fragment_text, &config);
    ensure!(
        missing.is_empty(),
        "the kernel's configuration lacks {}",
        missing.join(", ")
    );
    let kernel = build.join(kernel_file);
    // What the libkrun backend will read from it must say this
    // architecture, or no run would take it.
    let mut header = [0u8; 64];
    std::io::Read::read_exact(&mut std::fs::File::open(&kernel)?, &mut header)?;
    ensure!(
        microvm::libkrun::kernel::kind(&header).map(|boot| boot.arch.name()) == Some(arch.name()),
        "{} is not a kernel libkrun boots on {}",
        kernel.display(),
        arch.name()
    );
    let built = json!({
        "format": BUILD_FORMAT,
        "built": "kernel",
        "arch": arch.name(),
        "source": { "url": LINUX_SOURCE.0, "sha256": LINUX_SOURCE.1 },
        "fragment_sha256": hash::sha256_bytes(fragment_text.as_bytes()),
        "config_sha256": hash::sha256_bytes(config.as_bytes()),
        "files": {
            "kernel": Artifact {
                version: Some(format!("Linux 6.1.155 microvm {}", arch.name())),
                sha256: hash::sha256_file(&kernel)?,
                path: kernel,
            },
        },
    });
    let mut text = serde_json::to_vec_pretty(&built)?;
    text.push(b'\n');
    microvm::file::write_new(&out.join("build.json"), &text, 0o644)?;
    Ok(built)
}

/// The options `fragment` sets (`=y`) or unsets (`=n`) that `config`, the
/// resulting `.config`, does not have so.
fn missing_options<'a>(fragment: &'a str, config: &str) -> Vec<&'a str> {
    let set: std::collections::BTreeSet<&str> = config.lines().collect();
    fragment
        .lines()
        .filter(|line| line.starts_with("CONFIG_"))
        .filter(|line| match line.strip_suffix("=n") {
            Some(option) => set.contains(format!("{option}=y").as_str()),
            None => line.ends_with("=y") && !set.contains(line),
        })
        .collect()
}

fn rustc_version() -> Option<String> {
    let output = Command::new("rustc").arg("--version").output().ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_program_with_a_loader_is_not_static() {
        let this = std::fs::read(std::env::current_exe().unwrap()).unwrap();
        // The test binary is built for the host, with a loader.
        assert!(!is_static_elf(&this));
        assert!(!is_static_elf(b"#!/bin/sh\n"));
        assert!(!is_static_elf(b"\x7fELF\x02\x01"));
    }

    #[test]
    fn an_initramfs_is_not_made_of_a_dynamic_program_and_never_replaces_a_file() {
        let temp = tempfile::tempdir().unwrap();
        let out = temp.path().join("initramfs.cpio");
        let this = std::env::current_exe().unwrap();
        assert!(initramfs(&this, &out).is_err());
        assert!(!out.exists());
        std::fs::write(&out, b"kept").unwrap();
        assert!(initramfs(&this, &out).is_err());
        assert_eq!(std::fs::read(&out).unwrap(), b"kept");
    }

    #[test]
    fn a_kernel_source_that_is_not_the_pinned_archive_is_refused_and_nothing_is_made() {
        let temp = tempfile::tempdir().unwrap();
        let archive = temp.path().join("linux.tar.xz");
        std::fs::write(&archive, b"not linux").unwrap();
        let out = temp.path().join("out");
        let err = kernel(&archive, &out, None, 1, Arch::X86_64)
            .unwrap_err()
            .to_string();
        assert!(err.contains("not the pinned"), "{err}");
        assert!(!out.exists());
    }

    #[test]
    fn the_fragments_turn_on_what_the_guest_init_mounts() {
        let sets = |arch: Arch, option: &str| {
            arch.kernel_fragment()
                .contains(&format!("CONFIG_{option}=y\n"))
        };
        for arch in [Arch::X86_64, Arch::Aarch64] {
            for option in [
                "EXT4_FS",
                "SQUASHFS",
                "OVERLAY_FS",
                "VIRTIO_BLK",
                "VIRTIO_CONSOLE",
                "VIRTIO_MMIO",
                "VIRTIO_VSOCKETS",
                "DEVTMPFS",
            ] {
                assert!(sets(arch, option), "{} {option}", arch.name());
            }
        }
        // libkrun names the devices on the command line on x86_64, and in
        // the device tree on aarch64, whose console is a PL011.
        assert!(sets(Arch::X86_64, "VIRTIO_MMIO_CMDLINE_DEVICES"));
        assert!(sets(Arch::X86_64, "SERIAL_8250_CONSOLE"));
        assert!(sets(Arch::Aarch64, "SERIAL_AMBA_PL011_CONSOLE"));
    }

    #[test]
    fn the_two_fragments_differ_only_in_the_machine_and_its_console() {
        // What a guest can do must not depend on the processor it runs on:
        // every option outside the machine's own is in both fragments.
        let machine = [
            "64BIT",
            "RANDOM_TRUST_CPU",
            "HW_RANDOM",
            "HW_RANDOM_VIRTIO",
            "HYPERVISOR_GUEST",
            "PARAVIRT",
            "KVM_GUEST",
            "X86_LOCAL_APIC",
            "X86_IO_APIC",
            "X86_MPPARSE",
            "RELOCATABLE",
            "PHYSICAL_START",
            "SERIAL_8250",
            "SERIAL_8250_CONSOLE",
            "VIRTIO_MMIO_CMDLINE_DEVICES",
            "RTC_CLASS",
            "RTC_HCTOSYS",
            "RTC_DRV_PL031",
            "SERIAL_AMBA_PL011",
            "SERIAL_AMBA_PL011_CONSOLE",
        ];
        let options = |arch: Arch| -> std::collections::BTreeSet<&'static str> {
            arch.kernel_fragment()
                .lines()
                .filter(|line| line.starts_with("CONFIG_"))
                .filter(|line| {
                    let name = line["CONFIG_".len()..].split('=').next().unwrap_or("");
                    !machine.contains(&name)
                })
                .collect()
        };
        assert_eq!(options(Arch::X86_64), options(Arch::Aarch64));
    }

    #[test]
    fn each_architecture_names_its_target_and_its_kernel_file() {
        assert_eq!(Arch::X86_64.target(), "x86_64-unknown-linux-musl");
        assert_eq!(Arch::Aarch64.target(), "aarch64-unknown-linux-musl");
        assert_eq!(Arch::X86_64.kernel_file(), ("vmlinux", "vmlinux"));
        assert_eq!(
            Arch::Aarch64.kernel_file(),
            ("Image", "arch/arm64/boot/Image")
        );
        assert_eq!(Arch::X86_64.kernel_arch(), "x86");
        assert_eq!(Arch::Aarch64.kernel_arch(), "arm64");
    }

    #[test]
    fn a_source_that_is_not_the_workspace_is_refused_and_nothing_is_made() {
        let temp = tempfile::tempdir().unwrap();
        let out = temp.path().join("out");
        assert!(init(temp.path(), &out, Arch::X86_64).is_err());
        assert!(!out.exists());
    }

    #[test]
    fn an_option_is_missing_when_not_set_or_when_set_against_the_fragment() {
        let fragment = "# c\nCONFIG_A=y\nCONFIG_B=n\nCONFIG_C=y\n";
        let config = "CONFIG_A=y\nCONFIG_B=y\n# CONFIG_C is not set\n";
        assert_eq!(
            missing_options(fragment, config),
            ["CONFIG_B=n", "CONFIG_C=y"]
        );
        let config = "CONFIG_A=y\n# CONFIG_B is not set\nCONFIG_C=y\n";
        assert!(missing_options(fragment, config).is_empty());
    }

    #[test]
    fn a_program_is_for_the_architecture_its_elf_machine_names() {
        assert_eq!(Arch::X86_64.elf_machine(), 62);
        assert_eq!(Arch::Aarch64.elf_machine(), 183);
    }
}

/// `build e2fsprogs`: `mke2fs`, `e2fsck`, `debugfs` and `resize2fs` from
/// the pinned source ([`E2FSPROGS_SOURCE`]), built with this machine's C
/// compiler into the new directory `out`, each pinned in `build.json`
/// beside the setup's `e2fsprogs` section that names them. On Linux and on
/// macOS (with the Command Line Tools); the programs link e2fsprogs' own
/// libraries in and need only the system's C library. Nothing is left
/// when it fails.
pub fn e2fsprogs(source: &Path, out: &Path, jobs: usize) -> Result<Value> {
    let actual = hash::sha256_file(source).with_context(|| source.display().to_string())?;
    ensure!(
        actual == E2FSPROGS_SOURCE.1,
        "{} has SHA-256 {actual}, not the pinned {} ({})",
        source.display(),
        E2FSPROGS_SOURCE.1,
        E2FSPROGS_SOURCE.0
    );
    std::fs::create_dir(out).with_context(|| format!("{}: must not exist", out.display()))?;
    let made = build_e2fsprogs(source, out, jobs);
    if made.is_err() {
        let _ = std::fs::remove_dir_all(out);
    }
    made
}

fn build_e2fsprogs(source: &Path, out: &Path, jobs: usize) -> Result<Value> {
    let out = std::path::absolute(out)?.canonicalize()?;
    let log_path = out.join("build.log");
    let log = std::fs::File::create(&log_path)?;
    let run = |command: &mut Command, what: &str| -> Result<()> {
        let status = command
            .stdin(std::process::Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log.try_clone()?)
            .status()
            .with_context(|| format!("cannot run {what}"))?;
        ensure!(
            status.success(),
            "{what} failed ({status}); {} says why",
            log_path.display()
        );
        Ok(())
    };
    run(
        Command::new("tar")
            .arg("-xJf")
            .arg(std::path::absolute(source)?)
            .arg("-C")
            .arg(&out),
        "tar",
    )?;
    let tree = out.join(format!("e2fsprogs-{E2FSPROGS_VERSION}"));
    run(
        Command::new("./configure")
            .args(E2FSPROGS_CONFIGURE)
            .current_dir(&tree)
            .env("SOURCE_DATE_EPOCH", "1741219200"),
        "configure",
    )?;
    run(
        Command::new("make")
            .arg(format!("-j{jobs}"))
            .arg("all")
            .current_dir(&tree)
            .env("SOURCE_DATE_EPOCH", "1741219200"),
        "make",
    )?;
    let mut files = serde_json::Map::new();
    let mut setup = serde_json::Map::new();
    for (name, built) in E2FSPROGS_PROGRAMS {
        let path = out.join(name);
        std::fs::copy(tree.join(built), &path)
            .with_context(|| format!("the build left no {built}"))?;
        // A program that does not start here, or says another version, is
        // not the one this source builds.
        let said = Command::new(&path).arg("-V").output()?;
        let said = String::from_utf8_lossy(&said.stderr).into_owned()
            + &String::from_utf8_lossy(&said.stdout);
        ensure!(
            said.contains(&format!("{name} {E2FSPROGS_VERSION}")),
            "{} says {:?}, not {name} {E2FSPROGS_VERSION}",
            path.display(),
            said.lines().next().unwrap_or("")
        );
        let pin = Artifact {
            version: Some(format!("e2fsprogs {E2FSPROGS_VERSION}")),
            sha256: hash::sha256_file(&path)?,
            path,
        };
        files.insert(name.into(), serde_json::to_value(&pin)?);
        setup.insert(name.into(), serde_json::to_value(&pin)?);
    }
    std::fs::remove_dir_all(&tree)?;
    let built = json!({
        "format": BUILD_FORMAT,
        "built": "e2fsprogs",
        "host": microvm::doctor::host_name(),
        "source": { "url": E2FSPROGS_SOURCE.0, "sha256": E2FSPROGS_SOURCE.1 },
        "configure": E2FSPROGS_CONFIGURE,
        "files": files,
        "setup": { "e2fsprogs": setup },
    });
    let mut text = serde_json::to_vec_pretty(&built)?;
    text.push(b'\n');
    microvm::file::write_new(&out.join("build.json"), &text, 0o644)?;
    Ok(built)
}

#[cfg(test)]
mod e2fsprogs_tests {
    use super::*;

    #[test]
    fn a_source_that_is_not_the_pinned_one_is_refused_before_anything_is_made() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("e2fsprogs.tar.xz");
        std::fs::write(&source, b"not it").unwrap();
        let out = temp.path().join("out");
        let err = e2fsprogs(&source, &out, 1).unwrap_err().to_string();
        assert!(err.contains("not the pinned"), "{err}");
        assert!(!out.exists());
    }
}
