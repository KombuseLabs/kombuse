//! The guest platform environments run on here: the host's architecture,
//! since microvm's libkrun backend boots guests of the host's architecture
//! only (Firecracker is x86_64 only). Two hosts are taken: Linux on x86_64
//! (linux/amd64 guests, the qualified one) and macOS on Apple Silicon
//! (linux/arm64 guests); any other is refused. There is no emulation: an
//! image without a variant for this platform is refused when it is
//! prepared.

/// A guest platform.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Guest {
    /// Rust's and the catalog's name of the architecture (`x86_64`,
    /// `aarch64`).
    pub arch: &'static str,
    /// Docker's name of the architecture (`amd64`, `arm64`).
    pub docker_arch: &'static str,
    /// Docker's platform (`linux/amd64`, `linux/arm64`).
    pub docker_platform: &'static str,
}

/// x86-64 guests.
pub const X86_64: Guest = Guest {
    arch: "x86_64",
    docker_arch: "amd64",
    docker_platform: "linux/amd64",
};

/// arm64 guests.
pub const AARCH64: Guest = Guest {
    arch: "aarch64",
    docker_arch: "arm64",
    docker_platform: "linux/arm64",
};

impl Guest {
    /// The guests of the architecture Rust names `arch`.
    pub fn of(arch: &str) -> Option<Guest> {
        match arch {
            "x86_64" => Some(X86_64),
            "aarch64" => Some(AARCH64),
            _ => None,
        }
    }

    /// The guests this host runs, if environments run here at all: Linux
    /// on x86_64 or macOS on Apple Silicon.
    pub fn host() -> Option<Guest> {
        match (std::env::consts::OS, std::env::consts::ARCH) {
            ("linux", "x86_64") => Some(X86_64),
            ("macos", "aarch64") => Some(AARCH64),
            _ => None,
        }
    }
}

/// The host as people name it, for the service's view: `Linux x86_64`, the
/// qualified one, or `macOS arm64`.
pub fn host_name() -> String {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => "Linux x86_64".into(),
        ("macos", "aarch64") => "macOS arm64".into(),
        (os, arch) => format!("{os} {arch}"),
    }
}

/// What a static program for the guest is, by its ELF machine field:
/// `true` when `header` (its first 20 bytes or more) is a 64-bit
/// little-endian ELF for `guest`.
pub fn is_elf_for(header: &[u8], guest: Guest) -> bool {
    const EM_X86_64: u16 = 62;
    const EM_AARCH64: u16 = 183;
    let machine = match guest.arch {
        "x86_64" => EM_X86_64,
        _ => EM_AARCH64,
    };
    header.get(..6) == Some(b"\x7fELF\x02\x01")
        && header.get(18..20) == Some(&machine.to_le_bytes()[..])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_host_runs_guests_of_its_own_architecture() {
        match (std::env::consts::OS, std::env::consts::ARCH) {
            ("linux", "x86_64") => assert_eq!(host_name(), "Linux x86_64"),
            ("macos", "aarch64") => assert_eq!(host_name(), "macOS arm64"),
            _ => assert_eq!(Guest::host(), None),
        }
        if let Some(guest) = Guest::host() {
            assert_eq!(guest.arch, std::env::consts::ARCH);
        }
        assert_eq!(Guest::of("aarch64").unwrap().docker_platform, "linux/arm64");
        assert_eq!(Guest::of("x86_64").unwrap().docker_arch, "amd64");
        assert_eq!(Guest::of("riscv64"), None);
    }

    #[test]
    fn an_elf_is_for_the_guest_its_machine_names() {
        let mut h = vec![0u8; 64];
        h[..6].copy_from_slice(b"\x7fELF\x02\x01");
        h[18..20].copy_from_slice(&62u16.to_le_bytes());
        assert!(is_elf_for(&h, X86_64));
        assert!(!is_elf_for(&h, AARCH64));
        h[18..20].copy_from_slice(&183u16.to_le_bytes());
        assert!(is_elf_for(&h, AARCH64));
        assert!(!is_elf_for(b"#!/bin/sh\n", X86_64));
    }
}
