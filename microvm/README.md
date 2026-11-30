# microvm

Runs one command in a fresh microVM and hands back what it did: the
command's output, its exit status, the console, and the directory it worked
in. Two backends, [Firecracker](https://firecracker-microvm.github.io/) and
[libkrun](https://github.com/containers/libkrun), sit behind one interface;
the caller picks one, and nothing falls back to the other.

**Status: `microvm run --backend firecracker|libkrun` runs a spec on either backend, with the same guest init and job drive, ports and an egress; both pass the conformance suite on KVM.** This package is
being assembled in small steps from existing, tested code. What is built is
listed under [What works](#what-works); everything else in this README is
what the package is to be, not what it does.

VMs run on Linux on x86_64 with `/dev/kvm`, on either backend, and on
macOS on Apple Silicon on libkrun. On macOS the worker confines itself with
a Seatbelt profile where Linux has Landlock and a syscall filter, and the
libkrun suites pass (`tests/libkrun_vm.rs`, its egress with fence 0.3.1,
and `tests/workspace_vm.rs`), run by hand on macOS 26.6 with an ad hoc
signed worker. e2fsprogs for macOS are built from the pinned source
(`microvm build e2fsprogs`) and named in the setup; whether that build
works on a Mac is not checked yet. Not there yet: a release signature
(only an ad hoc one was used), and Firecracker, which refuses to launch
off Linux. Before 1.0, expect breaking changes between minor
versions.

## Packages

Three packages on crates.io, each keeping the library name used in code:

| Package | Library | What it is |
|---|---|---|
| `kombuse-microvm` | `microvm` | the interface every backend implements, specs, results, pinned files, trees; the backends and the rest as modules behind features; the command `microvm` |
| `kombuse-microvm-guest` | `microvm_guest` | the guest init (binary `microvm-init`) and its protocol |
| `kombuse-microvm-krun-worker` | `microvm_krun_worker` | the confined process that runs one libkrun VM (binary `microvm-krun-worker`) |

The features of `kombuse-microvm` (none is on by default):

| Feature | Module | What it adds |
|---|---|---|
| `firecracker` | `microvm::firecracker` | the Firecracker backend, its pinned downloads (`fetch`) and checks (`doctor::check`) |
| `libkrun` | `microvm::libkrun` | the libkrun backend |
| `backends` | `microvm::backends` | either backend, chosen explicitly (`AnyBackend`, `microvm-setup/1`) |
| `drive` | `microvm::drive` | the job drive both backends share |
| `egress` | `microvm::egress` | a way out of a VM through `fence proxy` |
| `image` | `microvm::image` | root file systems from recipes |
| `workspace` | `microvm::workspace` | persistent workspaces over these primitives |
| `fake`, `conformance` | `microvm::fake`, `microvm::conformance` | a backend that boots nothing, and the checks every backend must pass |
| `cli` | | the command `microvm`: `cargo install kombuse-microvm --features cli` |

Without the command line, as a library:

- the downloads of `microvm fetch`: `microvm::firecracker::fetch` for each
  of `microvm::firecracker::DOWNLOADS`;
- the checks of `microvm doctor`: `microvm::firecracker::doctor::check_with`
  and `microvm::libkrun::doctor::check`, gathered into a
  `microvm::doctor::Report` (`microvm-doctor/1`);
- `microvm build init`: build `microvm-init` of `kombuse-microvm-guest`
  for the guest's musl target, `x86_64-unknown-linux-musl` or
  `aarch64-unknown-linux-musl` (statically linked). The command builds
  it from a checkout of the source (`--source`, by default the directory
  it was built from), which an installed copy does not have;
- `microvm build initramfs`: `microvm::initramfs::newc` with the init as
  `init`;
- `microvm build e2fsprogs`: e2fsprogs 1.47.4 from kernel.org, configured
  with its own uuid and blkid libraries and without what the drives do
  not use, `make`; `mke2fs`, `e2fsck`, `debugfs` and `resize2fs` kept;
- `microvm build kernel`: Linux 6.1.155 from kernel.org, `make
  allnoconfig`, the fragment `kernel/x86_64.config` of this package merged
  in, `make vmlinux`; with `--arch aarch64` the fragment
  `kernel/aarch64.config` and `make Image`;
- `microvm run`: `microvm::backends::AnyBackend`.

## Requirements

What a run needs on the host, by part:

- every backend: Linux on x86_64, `/dev/kvm`, e2fsprogs (`mke2fs` 1.47.1
  or newer, `debugfs`, `e2fsck`, `resize2fs`), from `PATH` or pinned in
  the setup (`e2fsprogs`). macOS has none of its own: `microvm build
  e2fsprogs` builds them from the pinned source there (with the Command
  Line Tools), and the setup names them;
- Firecracker: the pinned Firecracker v1.18.0 and guest kernel 6.1.155
  (downloaded by `fetch`), `tar` to unpack the release;
- libkrun: the libkrun 1.19.8 shared library built with block devices
  (loaded at run time, never linked), the guest kernel built as above,
  Landlock ABI 6 or newer for the confined worker. On macOS in place of
  KVM and Landlock: Apple Silicon, the library built there
  (`cargo build --release -p libkrun --no-default-features --features
  blk`), the aarch64 guest kernel and init, and the worker signed with the
  entitlement `com.apple.security.hypervisor`
  (`worker/macos/hypervisor.entitlements`);
- the guest init: the Rust target of the guest's architecture,
  `x86_64-unknown-linux-musl` or `aarch64-unknown-linux-musl`;
- images (feature `image`): Docker and squashfs-tools (`mksquashfs`),
  from `PATH` or pinned in the setup (`mksquashfs`; on macOS Homebrew's
  `squashfs`, pinned);
- an egress only: `fence` 0.3.0 or newer (0.3.1 or newer on macOS), a
  separate companion binary that provides `fence proxy` (not yet bundled
  or published in this repository). Runs without a network grant, and all
  offline/stand-in tests, do not need it.

## What works

The library `microvm` has what every backend will share:

- `Artifact`: a file named by absolute path and SHA-256, read with a bound
  and refused when its bytes differ, and frozen into a read-only copy a run
  owns.
- `tree`: a directory identified by its digest (`identify`) and frozen into
  a new directory (`TreeSource::freeze`), walked descriptor by descriptor
  from `/` without following a link; only directories and single-link
  regular files, within fixed bounds. `digest_dir` computes the same digest
  for any directory.
- `file`: single files read with a bound, without following links, and new
  files written once, never replacing one.
- `RunDir`: a run's directory, created empty or found empty.
- `Spec` (`microvm-spec/1`) and `RunResult` (`microvm-result/1`): what to
  run and how it went, the same for every backend, documented in
  [contracts](contracts/microvm-spec-1.md).
- `machines`: every run posts a notice of its running VMM
  (`microvm-machine/1`, [contract](contracts/microvm-machine-1.md)) into
  one directory per user and takes it down when the VMM ends, with the
  run's `owner` from its spec; `list` gives the machines that run now and
  removes what a killed process left. `monitor`: the host's processors,
  memory and pressure stall information and each machine's processes
  (VMM and egress) read from `/proc`, two snapshots turned into rates
  (Linux; elsewhere it refuses). `control`: a Firecracker VM's API on
  `api.sock` in its run directory, which the notice names: its state,
  pause and resume, and its balloon, empty at start, through which the
  guest reports its memory every second and gives memory back to the host
  when it is inflated (it gives way when the guest runs short); libkrun
  has none.
- `backend`: the interface a backend implements (`Backend`, `Prepared`),
  what it says it can do (`Capabilities`), strict backend and profile names,
  and `prepare`, which refuses a spec the backend cannot run, naming every
  missing need, before anything is made.
- `kombuse-microvm-guest`: the guest init, `microvm-init`, PID 1 of every VM: an
  overlay over a read-only image and its layers, the job's user, ports to
  the host over vsock, the command ended at its time limit, and how it
  ended written back (`microvm-guest/1`,
  [contract](contracts/microvm-guest-1.md)). The test program `probe` does
  every action of the conformance suite.
- `microvm build init --out DIR` builds both statically for the guest's
  musl target (`--arch x86_64|aarch64`, by default this machine's;
  `rustup target add <target>` once), checks they need no loader and are
  programs of that architecture, and prints them pinned. It builds on
  Linux and on macOS; where the machine's C compiler cannot link the
  target (macOS, or Linux building for the other architecture), the
  toolchain's own linker (`rust-lld`) links the guest programs;
  `microvm build initramfs --init FILE --out FILE` packs the init as
  `/init` into a `newc` archive and prints it pinned.
- `microvm::egress`: a way out of a VM that has no network device:
  `fence proxy` (fence 0.3.0 or newer) on the socket a guest port ends
  at, letting through only the hosts a policy names and counting its
  ledger. It knows nothing of a backend; Firecracker connects the guest's
  port 3128 to it over vsock.
- `microvm::image`: root file systems from recipes. A recipe is a
  Dockerfile the caller gives; it must name every base image by digest,
  take Debian packages from snapshot.debian.org and check downloads with
  `sha256sum`. Docker builds it with an empty context, `mksquashfs` packs
  it into a pinned image, and it is booted once with `sh -c true` on any
  backend before it is kept. `microvm image build RECIPE --initramfs FILE
  --initramfs-sha256 HEX` and `microvm image show RECIPE` on the command
  line; images are kept in `$XDG_CACHE_HOME/microvm/images`.
- `kombuse-microvm-krun-worker`: the process that runs one libkrun VM, in Rust.
  It reads a `microvm-krun-worker/1` configuration, accepts no
  environment, keeps only the descriptors it is given, dies with its
  supervisor, checks the library, kernel and initramfs against their pins,
  loads libkrun 1.19.8 with `dlopen`, and, when confined, restricts itself
  with Landlock (ABI 6 or newer) and a syscall filter and proves it with
  negative probes before it hands itself to libkrun. A parity test (on KVM,
  ignored by default) boots the same guests with it and with the C worker
  it replaces: same exit status, same guest console lines, same output
  disk.
- `microvm build kernel --source linux-6.1.155.tar.xz --out DIR` builds the
  guest kernel for libkrun from the pinned kernel.org archive with
  `make allnoconfig` and the fragment in [kernel/x86_64.config](kernel/x86_64.config)
  (virtio over MMIO, ext4, squashfs, overlay, vsock, loopback; no network
  device), checks that every option of the fragment is set, and prints it
  pinned. Built twice here, it gave the same bytes. `--tools PREFIX` names
  where flex, bison and m4 are when the machine has none. `--arch aarch64`
  takes [kernel/aarch64.config](kernel/aarch64.config) and makes the raw
  `Image` libkrun boots on arm64. On an x86_64 machine the kernel's
  `CROSS_COMPILE` names the compiler, such as kernel.org's crosstool GCC
  14.2.0 (`CROSS_COMPILE=.../bin/aarch64-linux-`). Built that way and
  natively in a Linux arm64 container, every option of the fragment set;
  booted on macOS 26.6 (arm64) with libkrun 1.19.8 up to its init, on 19
  November 2026. The kernel's own build runs on Linux: on macOS the
  command refuses, and is run in a Linux container or VM.
- `microvm::libkrun::Libkrun`: the libkrun backend. Same spec, same guest
  init, same job drive (`microvm::drive`) as Firecracker; the VM runs in
  `microvm-krun-worker`, confined, started with an empty environment and a
  lifetime pipe, killed past the time limit or when cancelled. It boots
  the kernel of `microvm build kernel` and needs libkrun 1.19.8 built with
  block devices. libkrun boots guests of the host's architecture only: the
  backend reads from the kernel file whether it is an x86-64 `vmlinux`
  (booted as ELF, `console=ttyS0`) or an arm64 `Image` (booted raw,
  `console=ttyAMA0`), and refuses a kernel of another architecture than
  the host's before anything starts. Ports and the egress go as `microvm-ports/1` frames
  over one virtio console port, since the confined worker may not open
  sockets: the supervisor holds the other end and opens each
  connection's target. On x86_64 libkrun gives its devices the legacy
  interrupts, and a VM takes at most eight block devices (the image, the
  job drive, the layers and an upper drive); a spec that needs more is
  refused when it is prepared (`Capabilities::max_drives`). On aarch64 the
  guest init's limit of eight layers holds. Not offered yet: a root of
  single files.
- `microvm::drive`: the job drive both backends share: staged with
  `mke2fs -d`, read back with `debugfs`, never mounted, with the setup's
  pinned e2fsprogs or those of `PATH`. On a host whose file system does
  not tell names apart by case (APFS as macOS formats it), a tree out of
  the guest whose names differ only in case is not handed back: the
  result's `reason` lists the names (up to ten pairs), and nothing of the
  tree is written. On Linux nothing changes. Names that differ only in
  their Unicode normalization, which APFS also takes as one, are not
  checked yet.
- `microvm run --backend firecracker|libkrun [--setup FILE] [--run-dir DIR] SPEC`
  runs a `microvm-spec/1` on the backend named, built from the setup file
  ([microvm-setup/1](contracts/microvm-setup-1.md)), prints the result and
  exits with the command's status, or 125 when it has none. There is no
  default backend and no fallback; a spec the backend cannot run is
  refused with what it lacks, before anything is made. Ctrl-C cancels.
  `microvm::backends::AnyBackend` is the same choice for a program.
- `microvm fetch` downloads the pinned Firecracker v1.18.0 and guest
  kernel 6.1.155 into the cache (`--cache`, else
  `$XDG_CACHE_HOME/microvm/firecracker` or `~/.cache/microvm/firecracker`),
  hashed as they arrive; a file that does not match is not kept, one that
  is there with its pin is not downloaded again.
- `microvm doctor [--backend firecracker|libkrun] [--setup FILE] [--json]`
  says what a run on that backend needs on this machine, whether each need
  is met and what fixes it; exits with 1 while a need that is not
  optional is unmet. Without `--backend` it checks Firecracker, as before:
  a host it runs on (Linux on x86_64; on a Mac it says to use libkrun),
  `/dev/kvm`, the initramfs (`--initramfs FILE --initramfs-sha256 HEX`),
  the downloads, e2fsprogs, squashfs-tools, tar, and fence for an egress.
  For libkrun: a host it runs on (Linux on x86_64, macOS with Apple
  Silicon), the hypervisor (`/dev/kvm` or `kern.hv_support`), the
  library, the kernel (pinned and of this host's architecture), the
  initramfs, the worker (on macOS also signed with the hypervisor
  entitlement, read with `codesign`), e2fsprogs and fence. `--setup`
  takes the backend's files, e2fsprogs and fence from a setup file; for
  libkrun the default setup file is read when there is one. `--json`
  prints the report (`microvm-doctor/1`: `backend`, `host`, `ready`,
  `reason`, `checks`), whose `reason` is the one line a user interface
  shows: the first unmet need and what fixes it.
  `microvm::backends::Setup::backend` refuses a backend on a host it does
  not run on with the same reason.
- `microvm::firecracker::Firecracker`: the backend. It boots a
  `microvm-spec/1` with a root from a pinned image, layers over it, a kept
  upper layer, guest files under `/job/`, a tree in and out, a user,
  ports to Unix sockets or TCP addresses of the host and an egress; it builds the job
  drive with `mke2fs -d`, never mounts a drive on the host, ends a VM past
  its time limit or when cancelled, and writes `microvm-result/1`. Its
  tests run without KVM against a stand-in Firecracker; the conformance
  suite and the VM tests run on KVM, ignored by default
  (`tests/firecracker_vm.rs` says how).
- Feature `fake`: a backend that boots nothing, for tests of callers.
  Feature `conformance`: the checks every backend must pass (exit status,
  output, time limit, cancellation, tree in and out, refusals); the fake
  passes them.

## What it is to be

- **One run, one VM, one directory.** Nothing a run did is there for the
  next one. The guest has no network device unless a way out is named.
- **Pinned.** The VMM, the kernel, the guest init and every runtime file are
  named by path and SHA-256; a file that does not match is refused. With
  `with_verify_while_booting`, a backend hashes the image and its layers
  while the VM boots: one that does not match kills the VM, the run is
  `launch-failed` and nothing it wrote is published.
- **One guest init for both backends**, written in Rust and built
  statically, with one channel for the job and its status.
- **Explicit backends.** A backend states its capabilities before anything
  starts; a run that needs one it lacks is refused, with the need named.
- **Unknown is not zero.** What a run did not record stays absent in its
  result.
- **Builds from the command line**: `microvm build` makes the guest init,
  the initramfs and the kernel from pinned sources. The libkrun library is
  built from its own upstream sources, outside this package.

## Build and test

From a checkout of the source:

```sh
cargo test --release --all-features --manifest-path microvm/Cargo.toml --workspace
cargo install --path microvm --features cli    # the command `microvm`
```

Tests run without network and without KVM. Tests that boot a VM will be
opt-in and say so.

## Clean stop

`Prepared::run_control(Control { stop, cancel })` asks the init to terminate
its command and normally unmount writable state. `Outcome::Stopped` permits
`keep_upper`; cancel and timeout never retain it. The original `run(cancel)`
API remains available. Stop has its own channel on both backends, independent
of forwarded traffic and available without ports. This is a run primitive,
not yet a workspace registry or an IDE lifecycle.

`command.home: "root"` prepares `/home/<uid>` in the overlay. `tree.at`
imports a project into the overlay (for example `/workspace`); `tree.exclude`
omits named directories and prefix/suffix patterns from exports. Both preserve the
previous transient job behavior when omitted. See the spec contract for
ownership, bounds and guest compatibility.

`ways_in` exposes declared guest-loopback services through new host Unix
sockets on both backends, for example an SSH server. Connections and socket
cleanup belong to the run. The dedicated stop channel also works when a data
stream is blocked. SSH credentials and workspace lifecycle belong to callers.

## State merge

`Spec::merge(machine, root, timeout_ms)` creates an init operation that merges
the last two immutable state layers relative to the image and preceding
profile layers. It runs inside the VM, without executing an image program.
The host receives a new ext4 layer only after successful completion.

```sh
microvm layer merge lower.ext4 upper.ext4 --image image.json \
  --profile-layer profile.json --backend libkrun --setup setup.json -o merged.ext4
```

The image/profile files are JSON artifact descriptors (`path`, `sha256`,
optional `version`); state input files are hashed before preparation and
verified when frozen. Profile layers are optional and ordered bottom first.
The output must not exist. See the guest contract for supported OverlayFS
features. This operation copies the complete accumulated state; it does not
cache layers or retain history.

## Persistent workspaces

`microvm::workspace` owns the lifecycle over these primitives. It freezes a
resolved profile, imports a project, starts an independently owned generation,
waits for an application protocol prefix, and publishes a new state only after
a clean stop and successful merge. Setup cancellation and failed check-in keep
the previous head. An atomic snapshot binds head, revision and request receipt.
A generation can take inputs of its own (`own_session`: ports out and job
files, such as a route to a host proxy whose port changes), never persisted.
See [microvm-workspace/1](contracts/microvm-workspace-1.md).

```sh
microvm workspace create creation.json --directory /private/workspace --request-id create-1
microvm workspace inspect /private/workspace
microvm workspace start /private/workspace --request-id start-1 --revision 2
# Read the current revision from inspect before another mutation.
microvm workspace stop /private/workspace --request-id stop-1 --revision 4
microvm workspace capture /private/workspace --request-id capture-1 --revision 7
```

`creation.json` serializes `microvm::workspace::Creation`: a pinned `tree` and
`profile` containing the session spec, short import command, project path,
export exclusions, readiness port/prefix/deadline and maintenance deadline.
The CLI additionally requires `profile.runtime` with explicit `backend` and
`microvm-setup/1` configuration. No source definition is parsed here. Start
spawns the same executable as a detached owner; inspect remains read-only.
Control is a private Unix socket with same-user peer checks. `reconcile` is
explicit and refuses a live owner. `relayer` (library only) gives a
stopped workspace new layers and guest files above its base. `delete` records a tombstone; it retains
receipts and removes state/session/capture data. Completed request IDs replay
before revision checks. A failed receipt is an error, never Ready.

Real-VM workspace tests include editing project/home as UID 1000, two
stop/start cycles, capture, an abruptly killed owner on both backends and
CLI recovery, a VMM killed under a live owner (the session ends
`guest-failed`, the head stays), a full upper (`disk_mib`) freed inside the
session and checked in, and receipts replayed by new CLI processes. Unit
tests refuse a corrupt or linked `workspace.json` in every operation and
deletion of a running or lost session. These establish runtime behavior;
editor integration is a consumer's separate qualification.

Workspace guests have private Unix98 terminals. The kernel fragment exposes
ACL and security metadata for persisted files; both backend merge suites
exercise ACLs and file capabilities. Root-started bootstraps receive the same
root-owned frozen inputs as commands started unprivileged. Long-session KVM
tests keep a workspace usable after 125 seconds on each backend; no short
control-channel timeout ends an otherwise valid session.
