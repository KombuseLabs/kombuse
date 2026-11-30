# room

room keeps environments for persistent microVM workspaces: an environment is
defined in text (a subset of `devcontainer.json`), prepared once into an image,
an imported project and the inputs of an access session, and then started and
stopped as a workspace on `microvm::workspace` of the package
[kombuse-microvm](https://crates.io/crates/kombuse-microvm). Every session is a
fresh VM; what it changed is checked in as the workspace's next state.

Environments run on Linux on x86_64, the qualified platform, and on macOS
on Apple Silicon, where one was prepared, started, entered over ssh,
stopped and started again by hand through `room serve` (macOS 26.6, a
Debian Bookworm arm64 image, an access runtime taken from the same
release); nothing more is qualified there yet. A workspace with a network
grant, and a clone, need `fence proxy` on the host, which builds on macOS
only from fence 0.3.1 on; with an older fence they fail there. Guests are
of the host's architecture (`room::platform`): linux/amd64 on x86_64,
linux/arm64 on arm64, without emulation; images, the clone's image, the
catalog and the access runtime follow it. Before 1.0, expect breaking
changes between minor versions.

## Package and features

One package on crates.io, `kombuse-room`, library `room`. The definitions are
always there; every other part is a module behind a feature (none is on by
default):

| Feature | Module | What it adds |
|---|---|---|
| | `room::definition` | discovery, composition and validation of definitions |
| `rpc` | `room::rpc` | strict, bounded JSON frames over a private Unix socket |
| `import` | `room::import` | the bounded saved-project import |
| `catalog` | `room::catalog` | the client of a text environment catalog |
| `prepare` | `room::prepare` | preparation and the workspace lifecycle |
| `clone` | `room::clone` | a public GitHub repository cloned in a microVM |
| `service` | `room::service` | the environment service |
| `cli` | | the command `room`: `cargo install kombuse-room --features cli` |

## Requirements

Definitions, the framing, the import and the catalog client need nothing
beyond Rust. Preparing and running an environment (`prepare`, `service`,
`room`) needs what microvm needs for a run (Linux on x86_64, `/dev/kvm`,
Firecracker or libkrun, e2fsprogs), and Docker and squashfs-tools for the
image and the layers (e2fsprogs and `mksquashfs` are taken from the
runtime's setup when it pins them, else from `PATH`), the pinned OpenSSH client and `ssh-keygen` of the access runtime
([`contracts/room-access-1.md`](contracts/room-access-1.md), which also
says how `tools/access.py` builds its guest files for either
architecture), and `fence` (a separate companion binary providing
`fence proxy`, not yet published in this repository) only for a workspace
with a network grant and for a clone, whose run reaches GitHub through
it. Runs without a network grant and all offline tests do not need `fence`.
The README of kombuse-microvm lists the details.

## What works today

- **Definitions** (`room::definition`): discovery of project and global
  definitions, JSONC, ordered text composition through
  `customizations.kai.extends`, validation of the supported profile, a source
  revision over the exact texts, and export of a relative-only closure. The
  contract is [`contracts/room-devcontainer-1.md`](contracts/room-devcontainer-1.md).
  Records are written under room's names; kai's, where this code started,
  are still read. The contract lists both. For a project nobody picks a
  definition for (a clone), `choose` takes the project's own in the Dev
  Container tools' order, else the built-in `builtin:default` (Debian with
  git and build tools), and says why and what it skipped.
- **Local RPC framing** (`room::rpc`, feature `rpc`): strict, bounded JSON frames between
  local processes of one user over a private Unix socket with a same-UID peer
  check (the kernel's record of who connected: `SO_PEERCRED` on Linux,
  `getpeereid` on macOS), private files opened without following links, and
  canonical JSON. A protocol names itself in each envelope's `format`; the
  framing knows none. Directories are named by their real path: on macOS
  `/var` and `/tmp` are links, and a path through one is refused. A socket
  path too long for the system is refused with its length.
- **Project import** (`room::import`, feature `import`): a saved-file copy of a selected project
  directory, bound to its filesystem identity, walked without following links,
  with a shared exclusion list (secrets, VCS, dependencies, build output),
  and, for a directory, what git ignores: the patterns of every
  `.gitignore` in it and of `.git/info/exclude`, with git's precedence (a
  user's global excludes are not read, so the copy is the same on every
  computer). Its receipt (`room-import/2`) holds a digest of the copied
  tree. A clone's tree keeps its `.git` (`room-clone-import/1`).
- **Clone** (`room::clone`, feature `clone`): a public GitHub repository
  (`https://github.com/<owner>/<name>`, an optional branch, tag or commit)
  fetched at depth 1 in a microVM whose one way out is `github.com:443`,
  with object checks, no hooks and HTTPS only, into a new directory put in
  place whole: the tree with its `.git` and a record (`room-clone/1`) of the
  origin and the tree's digest. Preparation takes the tree and the origin;
  the workspace then imports and checks in `.git` with the project.
  Contract: [`contracts/room-clone-1.md`](contracts/room-clone-1.md). Tested
  without a VM or network (the script against a local repository with the
  host's git); not yet run against GitHub in a VM.
- **Catalog client** (`room::catalog`, feature `catalog`): list and versions of a text environment
  catalog over HTTPS (or loopback HTTP), and installation of one definition
  closure after its sizes and SHA-256 digests and its composition are checked,
  into a new directory put in place whole. A version for another guest
  architecture than the host's (`guestArchitecture`) is refused.
- **Session inputs** (`room::prepare::Session`): ports out of the guest,
  shell variables of one session (a model route and its placeholder, say)
  and the egress granted at this start, handed from `start` to the owner in
  a private file bound to the request, given to
  `microvm::workspace::own_session` and sourced last by the frozen guest
  environment from `/job/session-env.sh`; never part of the prepared
  record, the snapshot or a check-in. With an egress, that file also sets
  `HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY` and `NO_PROXY` (upper and lower
  case) to the egress proxy on the guest's `127.0.0.1:3128`, so login
  shells, the editor's server and its terminals reach the granted hosts
  without naming a proxy; without one no proxy variable is set. The
  service reads the runtime configuration's `ways_out.egress` again at
  every start (`Host::egress`, `Host::start` gets it), so a grant made
  after a copy was prepared reaches its next start and a removed one
  leaves it. Copies prepared before room 0.5.0 froze their egress at
  preparation and keep it when a start grants none. `room serve` passes
  the grant and the owner only.
- **Owner of a running copy**: at every start the service names the copy
  as its machine is listed (`microvm::machines`, `microvm-machine/1`):
  program `room`, kind `workspace`, the workspace id, labelled with the
  project and the copy's name (`Host::start` gets it; the host puts it
  into the session's `owner`). The check-in merge is listed under the
  same owner; a clone run as kind `clone` with the clone's id.
- **Host name**: the guest's host name is the definition's `name` as a DNS
  label (lower-case letters, digits and `-`, at most 63 bytes; `workspace`
  when nothing is left), set at every start through the image's
  `hostname` command; an image without one keeps the kernel's.
- **Preparation and lifecycle** (`room::prepare`, feature `prepare`): a resolved definition, a
  checked image, the project import, an SSH access layer, guest scripts (users,
  setup markers, sshd) and workspace-scoped keys frozen into a prepared
  directory; then start (a detached owner), stop with check-in, reconcile,
  capture and a generation-bound SSH connection, on `microvm::workspace`. What a
  caller adds (an editor's layer, files and checks, the program that owns
  sessions) comes through the `Caller` and `Commands` traits. Prepared records
  keep kai's format name and fields.
- **Copies across updates** (`room::prepare::pins`): a copy starts with the
  runtime it was prepared with, never with the runtime configuration as it
  stands later. `pins(directory)` lists what a copy names outside its
  directory (runtime, `ssh`, the caller's pinned fields), so an installation
  keeps an older runtime while a copy names it. `copies(registry)` lists a
  registry's copies, and `names(pins, root)` says whether a directory is
  still needed. A copy prepared by room 0.5.0 is kept in
  `tests/golden/upgrade-0.5.0`, and the tests load it, start it, stop it and
  capture it. `relayer(directory, …)` gives a copy that is not running new
  layers from its caller as it is now (an editor that updated itself),
  crash-safe across its two records. Contract:
  [`contracts/room-prepared-1.md`](contracts/room-prepared-1.md).
- **The environment service** (`room::service`, feature `service`): the registry of projects,
  definition selections and prepared copies, with request replay, asynchronous
  preparation and start/stop/reconcile/remove/delete jobs, the text catalog and
  definition extension/export, served to same-user desktop clients over
  `room::rpc` (`room-rpc/1`; kai's first name `kai-desktop-rpc/1` is still accepted). The program hosting it supplies
  a `Host`: its own configuration check, preparation with its caller, the
  program that owns sessions, and opening a copy in its editor. kai hosts it
  today (`kai env serve`). A client can also clone a public GitHub
  repository into the registry (`source.clone`); it becomes a selected
  project with its origin, and its chosen definition (`builtin:default`
  when it has none room supports) its selection. Contract:
  [`contracts/room-service-rpc-1.md`](contracts/room-service-rpc-1.md).
- **Baselines** (in `room::service`): `baseline.capture|list|get|delete`, a
  frozen copy of a stopped copy's checked-in project under an id other programs
  bind to; contract [`contracts/room-baselines-1.md`](contracts/room-baselines-1.md).
- **The `room` command** (feature `cli`): `room serve --config FILE` hosts the
  service by itself, with the access runtime of
  [`contracts/room-access-1.md`](contracts/room-access-1.md) and no editor
  (`workspace.open` is refused; `workspace.endpoint` gives the ssh connection);
  `room own` and `room connect` are what it starts for a session and puts in
  the ssh configuration; `room clone` clones a repository (`room-clone/1`).

## Planned, not built here yet

Running a command in a started workspace, extending
a definition with commands, and per-session machine size and disk. Private repositories and submodules.

## Building and testing

From a checkout of the source, room builds by itself, with its own
`Cargo.lock` and `target/`:

```sh
cargo test --locked --all-features --manifest-path room/Cargo.toml
cargo clippy --locked --all-targets --all-features --manifest-path room/Cargo.toml -- -D warnings
```

Tests need no network, VM or model.
