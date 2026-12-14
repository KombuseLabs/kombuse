# Security Policy

## Scope

This repository publishes Rust libraries and command-line tools from Kombuse Labs,
including security-sensitive isolation, local IPC, and software-update components:

- `kombuse-fence`
  (bubblewrap/Landlock/seccomp sandboxing and host-allowlist egress proxy)
- `kombuse-microvm`, `kombuse-microvm-guest`, `kombuse-microvm-krun-worker`
  (microVM launch, guest init, Landlock/seccomp/Seatbelt confinement, egress wiring)
- `kombuse-room`
  (local Unix-socket peer-credential RPC, workspace import/preparation, SSH access, clone isolation)
- `kombuse-tauron`
  (minisign package verification, archive extraction, staged rollout and shell/frontend updates)

## Supported Versions

Security fixes are applied to the latest published version of each crate on
[crates.io](https://crates.io) and the `main` branch of this repository.

## Reporting a Vulnerability

**Please do not report security vulnerabilities through public GitHub issues,
discussions, or pull requests.**

Instead, report vulnerabilities privately through GitHub's Private Vulnerability
Reporting on this repository:

- <https://github.com/KombuseLabs/kombuse/security/advisories/new>

When reporting, please include as much of the following as possible:

- Affected crate name and version (or commit SHA)
- Operating system, architecture, and relevant runtime versions (e.g., kernel, Firecracker, libkrun)
- Clear reproduction steps or a minimal proof of concept
- Assessment of security impact and any suggested mitigation

## Response Expectations

- We aim to acknowledge receipt of a private security report within 5 business days.
- Once confirmed, we will work with you on a fix, release timing, and coordinated
  disclosure via a GitHub Security Advisory.
