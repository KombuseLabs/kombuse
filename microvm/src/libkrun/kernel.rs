//! Which guest kernel a libkrun run boots, read from the kernel file itself.
//!
//! libkrun boots a guest of the host's architecture only: on x86_64 the
//! `vmlinux` of `microvm build kernel` (an x86-64 ELF), on arm64 (Apple
//! Silicon with HVF, or Linux with KVM) the `Image` of `microvm build kernel
//! --arch aarch64` (the arm64 boot image, magic `ARM\x64` at byte 56). The
//! kernel's format and its command line follow from that, so the setup
//! names only the file. A kernel of another architecture, or a file that is
//! neither, is refused before anything starts.

use std::io::Read as _;
use std::path::Path;

use microvm::{Error, Result};
use microvm_krun_worker::KernelFormat;

/// The architectures libkrun boots a guest of.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Arch {
    /// x86-64.
    X86_64,
    /// arm64.
    Aarch64,
}

impl Arch {
    /// The host's architecture, if libkrun boots guests of it.
    pub fn host() -> Option<Arch> {
        Arch::named(std::env::consts::ARCH)
    }

    /// The architecture with Rust's name for it (`x86_64`, `aarch64`).
    pub fn named(name: &str) -> Option<Arch> {
        match name {
            "x86_64" => Some(Arch::X86_64),
            "aarch64" => Some(Arch::Aarch64),
            _ => None,
        }
    }

    /// Rust's name for it.
    pub fn name(self) -> &'static str {
        match self {
            Arch::X86_64 => "x86_64",
            Arch::Aarch64 => "aarch64",
        }
    }
}

/// How a kernel of each architecture is booted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Boot {
    /// The kernel's architecture.
    pub arch: Arch,
    /// How libkrun loads it.
    pub format: KernelFormat,
    /// Its command line; libkrun adds the devices.
    pub cmdline: &'static str,
}

/// x86-64: the serial console, a reset through the keyboard controller that
/// ends the VM, a reset one second after a panic, only errors and worse on
/// the console.
const X86_64: Boot = Boot {
    arch: Arch::X86_64,
    format: KernelFormat::Elf,
    cmdline: "console=ttyS0 reboot=k panic=1 loglevel=4",
};

/// arm64: the PL011 serial console; a reset is PSCI's `SYSTEM_RESET`, which
/// ends the VM; a reset one second after a panic, only errors and worse on
/// the console.
const AARCH64: Boot = Boot {
    arch: Arch::Aarch64,
    format: KernelFormat::Raw,
    cmdline: "console=ttyAMA0 panic=1 loglevel=4",
};

const EM_X86_64: u16 = 62;

/// The architecture of a kernel whose first 64 bytes are `header`: an
/// x86-64 ELF or an arm64 `Image`.
pub fn kind(header: &[u8]) -> Option<Boot> {
    if header.get(..6) == Some(b"\x7fELF\x02\x01") {
        let machine = header.get(18..20).map(|b| u16::from_le_bytes([b[0], b[1]]));
        return match machine {
            Some(EM_X86_64) => Some(X86_64),
            _ => None,
        };
    }
    if header.get(56..60) == Some(b"ARM\x64") {
        return Some(AARCH64);
    }
    None
}

/// How the kernel at `path` is booted on this host; refused when it is not
/// a kernel libkrun boots here.
pub fn boot(path: &Path) -> Result<Boot> {
    let mut header = [0u8; 64];
    let read = std::fs::File::open(path)
        .and_then(|mut f| f.read_exact(&mut header))
        .map_err(|source| Error::Io {
            path: path.to_path_buf(),
            source,
        });
    read?;
    let Some(boot) = kind(&header) else {
        return Err(Error::Refused(format!(
            "{} is neither an x86-64 ELF kernel nor an arm64 Image",
            path.display()
        )));
    };
    match Arch::host() {
        Some(host) if host == boot.arch => Ok(boot),
        host => Err(Error::Refused(format!(
            "{} is a kernel for {}; libkrun on this host ({}) boots only {} guests",
            path.display(),
            boot.arch.name(),
            std::env::consts::ARCH,
            host.map_or("no", Arch::name),
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EM_AARCH64: u16 = 183;

    fn elf(machine: u16) -> Vec<u8> {
        let mut h = vec![0u8; 64];
        h[..6].copy_from_slice(b"\x7fELF\x02\x01");
        h[18..20].copy_from_slice(&machine.to_le_bytes());
        h
    }

    fn image() -> Vec<u8> {
        let mut h = vec![0u8; 64];
        h[56..60].copy_from_slice(b"ARM\x64");
        h
    }

    #[test]
    fn an_x86_64_elf_boots_as_elf_with_the_serial_console() {
        let boot = kind(&elf(EM_X86_64)).unwrap();
        assert_eq!(boot.arch, Arch::X86_64);
        assert_eq!(boot.format, KernelFormat::Elf);
        assert!(boot.cmdline.contains("console=ttyS0"));
    }

    #[test]
    fn an_arm64_image_boots_raw_with_the_pl011_console() {
        let boot = kind(&image()).unwrap();
        assert_eq!(boot.arch, Arch::Aarch64);
        assert_eq!(boot.format, KernelFormat::Raw);
        assert!(boot.cmdline.contains("console=ttyAMA0"));
        assert!(!boot.cmdline.contains("reboot=k"));
    }

    #[test]
    fn other_files_are_not_kernels() {
        assert_eq!(
            kind(&elf(EM_AARCH64)),
            None,
            "arm64 boots an Image, not an ELF"
        );
        assert_eq!(kind(&elf(40)), None);
        assert_eq!(kind(b"#!/bin/sh\n"), None);
        assert_eq!(kind(&[0u8; 64]), None);
    }

    #[test]
    fn a_kernel_of_another_architecture_is_refused_and_says_which() {
        let dir = tempfile::tempdir().unwrap();
        let (ours, theirs) = match Arch::host() {
            Some(Arch::Aarch64) => (image(), elf(EM_X86_64)),
            _ => (elf(EM_X86_64), image()),
        };
        let path = dir.path().join("kernel");
        std::fs::write(&path, &theirs).unwrap();
        let err = boot(&path).unwrap_err().to_string();
        assert!(err.contains("libkrun on this host"), "{err}");
        std::fs::write(&path, &ours).unwrap();
        if Arch::host().is_some() {
            assert_eq!(boot(&path).unwrap().arch, Arch::host().unwrap());
        }
        std::fs::write(&path, b"short").unwrap();
        assert!(boot(&path).is_err());
    }
}
